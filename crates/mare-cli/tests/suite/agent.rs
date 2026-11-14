//! Agent loop with the scripted faux model: tool execution, batching, turn-stopping, retries,
//! abort, steer, follow-up and tool errors (pi agent-session-*, Codex abort_tasks/pending_input).

use crate::common::*;
use serde_json::json;

#[tokio::test]
async fn tool_call_edits_file_and_session_resumes_with_same_context() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("hello.txt"), "hello\nworld\n").unwrap();
        let script = json!([
            { "text": "Reading.", "tool_calls": [{ "name": "read", "arguments": { "path": "hello.txt" } }] },
            { "tool_calls": [{ "name": "edit", "arguments": { "path": "hello.txt",
                "old_string": "world", "new_string": "mare" } }] },
            { "text": "Changed world to mare." }
        ]);
        let h = env.host().faux(script.clone()).build().await;
        let res = h.prompt("rename world", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert_eq!(res["text"], "Changed world to mare.");
        assert_eq!(std::fs::read_to_string(env.cwd.join("hello.txt")).unwrap(), "hello\nmare\n");
        // user, assistant(read), result, assistant(edit), result, assistant(final)
        assert_eq!(res["messages"].as_array().unwrap().len(), 6);
        h.shutdown().await;

        let h = env.host().faux(script).resume().build().await;
        assert_eq!(h.state().await["message_count"], 6);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn readonly_calls_batch_and_turn_stopping_can_continue() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "alpha\n").unwrap();
        std::fs::create_dir(env.cwd.join("d")).unwrap();
        let script = json!([
            { "tool_calls": [
                { "name": "read", "arguments": { "path": "a.txt" } },
                { "name": "ls", "arguments": { "path": "d" } } ] },
            { "text": "first" },
            { "text": "second" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"local n = 0
            C:on("agent/turn-stopping", function() n = n + 1; if n == 1 then return { message = "continue" } end end)"#,
        )
        .await;
        let res = h.prompt("go", json!({})).await.unwrap();
        assert_eq!(res["text"], "second", "turn-stopping kept the loop going");
        let msgs = res["messages"].as_array().unwrap();
        // user, assistant(2 calls), result(read), result(ls), assistant(first), user(continue), assistant(second)
        assert_eq!(msgs.len(), 7, "{res}");
        assert_eq!((msgs[2]["tool_name"].as_str(), msgs[3]["tool_name"].as_str()), (Some("read"), Some("ls")));
        assert!(msgs[2]["content"][0]["text"].as_str().unwrap().contains("alpha"));
        assert_eq!(msgs[5]["content"][0]["text"], "continue");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn transient_model_error_is_retried() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([{ "error": "overloaded", "retryable": true }, { "text": "recovered" }]);
        let h = env
            .host()
            .faux(script)
            .config(json!({ "plugins": { "llm": { "retry_base_ms": 5 } } }))
            .no_session()
            .build()
            .await;
        let res = h.prompt("hi", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert_eq!(res["text"], "recovered");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn non_retryable_model_error_is_surfaced() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([{ "error": "invalid api key", "retryable": false }, { "text": "never" }]);
        let h = env.host().faux(script).no_session().build().await;
        let res = h.prompt("hi", json!({})).await.unwrap();
        assert!(res["error"].as_str().unwrap_or("").contains("invalid api key"), "{res}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn context_overflow_compacts_once_and_retries() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            // A real overflow leaves enough history for the wrapped summary to be smaller.
            // The old seven-byte answer was shorter than the summary wrapper itself.
            { "text": "looking ".repeat(300), "tool_calls": [{ "name": "ls", "arguments": {} }] },
            { "error": "prompt is too long", "kind": "context_overflow" },
            { "text": "## Original Request\nlook around" },
            { "text": "after compaction" }
        ]);
        let h = env
            .host()
            .faux(script)
            .config(json!({ "plugins": { "compact": { "keep_recent_tokens": 1 } } }))
            .no_session()
            .build()
            .await;
        let res = h.prompt("look", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert_eq!(res["text"], "after compaction");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn context_overflow_stops_if_even_the_summary_cannot_shrink_history() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "text": "looking", "tool_calls": [{ "name": "ls", "arguments": {} }] },
            { "error": "prompt is too long", "kind": "context_overflow" },
            { "text": "## Original Request\nlook around" },
            { "text": "## Original Request\nlook around" },
            { "text": "## Original Request\nlook around" },
            { "text": "must not retry with a larger context" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(&h, "COMPACT_ATTEMPTS = 0; C:on('compact/start', function() COMPACT_ATTEMPTS = COMPACT_ATTEMPTS + 1 end)").await;
        let res = h.prompt("look", json!({})).await.unwrap();
        assert!(res["error"].as_str().unwrap_or("").contains("prompt is too long"), "{res}");
        assert_ne!(res["text"], "must not retry with a larger context");
        let (attempts, committed): (i64, i64) = eval(
            &h,
            "local n = 0; for _, m in ipairs(A:messages()) do if m.compaction then n = n + 1 end end; return COMPACT_ATTEMPTS, n",
        )
        .await;
        assert_eq!(attempts, 1, "a nonshrinking full-range summary must stop immediately");
        assert_eq!(committed, 0, "a larger summary must not replace the original history");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn abort_mid_stream_ends_the_turn() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([{ "text": "x".repeat(4000), "delay_ms": 10 }, { "text": "next" }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(&h, "STREAM_STARTED = false; C:on('agent/stream', function(e) if e.type == 'text_delta' then STREAM_STARTED = true end end)").await;
        let h2 = h.clone();
        let run = tokio::task::spawn_local(async move { h2.prompt("long answer please", json!({})).await.unwrap() });
        wait_until(60, "stream to start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return STREAM_STARTED").await }
        })
        .await;
        // the 60 s ceiling only guards a hang; the stop itself must be prompt even under load
        let aborted_at = std::time::Instant::now();
        h.abort().await.unwrap();
        let res =
            tokio::time::timeout(std::time::Duration::from_secs(60), run).await.expect("abort was ignored").unwrap();
        let stop = aborted_at.elapsed();
        assert!(stop < std::time::Duration::from_secs(5), "the turn took {stop:?} to stop after the abort");
        assert_eq!(res["error"], "aborted", "{res}");
        assert!(!h.is_busy().await);
        assert!(eval::<bool>(&h, "local lease=mare.request_lease(); if not lease then return false end; lease:release(); return true").await, "abort must release the request lease");
        // what was streamed is kept (marked interrupted) and the model sees an abort marker
        let msgs = res["messages"].as_array().unwrap();
        let partial = msgs.iter().find(|m| m["role"] == "assistant").expect("partial assistant kept");
        assert_eq!(partial["interrupted"], true, "{partial}");
        assert!(partial["content"][0]["text"].as_str().unwrap().starts_with("xxxxxxxx"), "{partial}");
        assert_eq!(msgs.last().unwrap()["turn_aborted"], true, "{res}");
        // the next prompt starts cleanly
        let res = h.prompt("again", json!({})).await.unwrap();
        assert_eq!(res["text"], "next", "{res}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cancelled_lua_request_scope_releases_its_lease() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let task =
            h.lua().load("local lease <close> = assert(mare.request_lease()); mare.task.sleep(5000)").exec_async();
        assert!(tokio::time::timeout(std::time::Duration::from_millis(100), task).await.is_err());
        assert!(
            eval::<bool>(
                &h,
                "local lease=mare.request_lease(); if not lease then return false end; lease:release(); return true"
            )
            .await
        );
        h.shutdown().await;
    })
    .await
}

/// The request gate's public API (SPEC §3.6 part five): one lease at a time, released by
/// `:release()`; `mare.reload_version()` moves with every reload; the old underscore names are
/// deprecated aliases for one release (they warn, naming the new name).
#[tokio::test]
async fn request_lease_and_reload_version_are_public_with_deprecated_aliases() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let (busy, again): (String, bool) = eval(
            &h,
            r#"local a = assert(mare.request_lease())
               local b, why = mare.request_lease()
               assert(b == nil)
               a:release()
               local c = mare.request_lease()
               if c then c:release() end
               return why, c ~= nil"#,
        )
        .await;
        assert!(busy.contains("another request is in progress"), "{busy}");
        assert!(again, "a released lease can be taken again");
        let v1: String = eval(&h, "return mare.reload_version()").await;
        h.kernel.reload(Some("copy")).await.unwrap();
        assert_ne!(eval::<String>(&h, "return mare.reload_version()").await, v1, "a reload changes the version");
        let (same, warned): (bool, String) = eval(
            &h,
            r#"local seen = {}
               mare.ui.notify = function(m) seen[#seen + 1] = m end
               local d = mare._request_lease(); if d then d:release() end
               local same = d ~= nil and mare._reload_version() == mare.reload_version()
               return same, table.concat(seen, "\n")"#,
        )
        .await;
        assert!(same, "the aliases still work");
        assert!(warned.contains("mare._request_lease is deprecated, use mare.request_lease instead"), "{warned}");
        assert!(warned.contains("mare._reload_version is deprecated, use mare.reload_version instead"), "{warned}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn steer_while_busy_reaches_the_next_request() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "text": "y".repeat(1600), "delay_ms": 10, "tool_calls": [{ "name": "ls", "arguments": {} }] },
            { "text": "steered" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"REQS = {} C:on("request/build", function(req) REQS[#REQS + 1] = mare.json.encode(req.messages) end)"#,
        )
        .await;
        let h2 = h.clone();
        let run = tokio::task::spawn_local(async move { h2.prompt("start", json!({})).await.unwrap() });
        wait_until(WAIT_SECS, "turn to start", || {
            let h = h.clone();
            async move { h.is_busy().await }
        })
        .await;
        h.steer("use the src dir").await.unwrap();
        let res = run.await.unwrap();
        assert_eq!(res["text"], "steered", "{res}");
        let second: String = eval(&h, "return REQS[2] or ''").await;
        assert!(second.contains("use the src dir"), "steer missing from the next request: {second}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn follow_up_runs_after_the_current_turn() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([{ "text": "z".repeat(1600), "delay_ms": 5 }, { "text": "follow answer" }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        let h2 = h.clone();
        let run = tokio::task::spawn_local(async move { h2.prompt("first", json!({})).await.unwrap() });
        wait_until(WAIT_SECS, "turn to start", || {
            let h = h.clone();
            async move { h.is_busy().await }
        })
        .await;
        h.follow_up("and then this").await.unwrap();
        run.await.unwrap();
        wait_until(WAIT_SECS, "follow-up turn", || {
            let h = h.clone();
            async move {
                let last: String = eval(&h, "local m = A:messages(nil); local l = m[#m]; return l.role .. ':' .. ((l.content[1] or {}).text or '')").await;
                last == "assistant:follow answer" && !h.is_busy().await
            }
        })
        .await;
        let order: String = eval(
            &h,
            r#"local t = {} for _, m in ipairs(A:messages(nil)) do if m.role == "user" then t[#t + 1] = m.content[1].text end end
               return table.concat(t, "|")"#,
        )
        .await;
        assert_eq!(order, "first|and then this");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn tool_error_is_reported_to_the_model() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "missing.txt" } }] },
            { "tool_calls": [{ "name": "no_such_tool", "arguments": {} }] },
            { "text": "handled" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
        h.kernel.add_tap(tx);
        let res = h.prompt("go", json!({})).await.unwrap();
        let mut terminal = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if ev.name == "agent/tool-result" {
                terminal.push(ev.payload);
            }
        }
        assert_eq!(terminal.len(), 2, "{terminal:?}");
        for event in &terminal {
            assert_eq!(event["result_status"], "error");
            assert_eq!(event["execution_status"], "unknown");
            assert_eq!(event["call"]["id"], event["message"]["tool_call_id"]);
            assert_eq!(event["message"]["is_error"], true);
        }
        assert_eq!(res["text"], "handled");
        let msgs = res["messages"].as_array().unwrap();
        let results: Vec<_> = msgs.iter().filter(|m| m["role"] == "tool_result").collect();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r["is_error"] == true), "{results:?}");
        assert!(results[1]["content"].to_string().contains("Unknown tool"), "{:?}", results[1]);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn truncated_response_fails_its_tool_calls_without_running_them() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "stop": "length", "tool_calls": [{ "name": "write", "arguments": { "path": "cut.txt", "content": "half" } }] },
            { "text": "retrying smaller" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        let res = h.prompt("write it", json!({})).await.unwrap();
        assert!(!env.cwd.join("cut.txt").exists(), "a call from a truncated response ran");
        let results = tool_results(&h).await;
        assert!(results.contains("output token limit"), "{results}");
        assert_eq!(res["text"], "retrying smaller", "the model gets another turn");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn parallel_safe_calls_respect_max_parallel_and_keep_model_order() {
    local(async {
        let env = TestEnv::new().await;
        let calls: Vec<_> = (1..=5).map(|i| json!({ "name": "probe", "arguments": { "i": i } })).collect();
        let script = json!([{ "tool_calls": calls }, { "text": "done" }]);
        let h = env
            .host()
            .faux(script)
            .no_session()
            .config(json!({ "plugins": { "agent": { "max_parallel": 2 } } }))
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"RUNNING, PEAK, ORDER = 0, 0, {}
            T:register(C, "probe", { description = "x", parameters = { type = "object", properties = {} },
                concurrency_safe = function(args) return args.i ~= 99 end,
                execute = function(args)
                    RUNNING = RUNNING + 1; PEAK = math.max(PEAK, RUNNING)
                    mare.task.sleep(60 - args.i * 10) -- later calls finish first
                    RUNNING = RUNNING - 1
                    return "r" .. args.i
                end })
            C:on("agent/message", function(ev)
                if ev.message.role == "tool_result" then ORDER[#ORDER + 1] = ev.message.content[1].text end
            end)"#,
        )
        .await;
        let res = h.prompt("go", json!({})).await.unwrap();
        assert_eq!(res["text"], "done", "{res}");
        let (peak, order): (i64, String) = eval(&h, "return PEAK, table.concat(ORDER, ',')").await;
        assert_eq!(peak, 2, "max_parallel caps concurrency");
        assert_eq!(order, "r1,r2,r3,r4,r5", "results commit in the model's order");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_paused_turn_continues_without_a_user_message() {
    local(async {
        let env = TestEnv::new().await;
        // Anthropic pause_turn: the paused reply goes back as it is and the server continues; no
        // user message is added in between (Kimi anthropic.ts:62-91)
        let script = json!([{ "text": "searching", "stop": "paused" }, { "text": "found it" }]);
        let h = env.host().faux(script).no_session().build().await;
        let res = h.prompt("look it up", json!({})).await.unwrap();
        assert_eq!(res["text"], "found it", "{res}");
        let roles: Vec<&str> = res["messages"].as_array().unwrap().iter().filter_map(|m| m["role"].as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "assistant"], "{res}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn the_same_tool_call_repeated_gets_a_reminder_but_still_runs() {
    local(async {
        let env = TestEnv::new().await;
        let ls = json!({ "tool_calls": [{ "name": "ls", "arguments": { "path": "." } }] });
        let script = json!([ls, ls, ls, { "text": "done" }]);
        let h = env.host().faux(script).no_session().build().await;
        let res = h.prompt("look around", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        let msgs = serde_json::to_string(&res["messages"]).unwrap();
        // dsh repeat-tool-reminder: advisory at the 3rd identical call, never a refusal
        assert!(msgs.contains("You are repeating the exact same tool call"), "{msgs}");
        let results = res["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "tool_result").count();
        assert_eq!(results, 3, "every call still ran");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn the_repeat_reminder_preview_cuts_cjk_and_emoji_arguments_on_character_boundaries() {
    local(async {
        let env = TestEnv::new().await;
        let ls = json!({ "tool_calls": [{ "name": "ls", "arguments": { "path": "日本語のパス🙂🙂" } }] });
        let script = json!([ls, ls, ls, { "text": "done" }]);
        let cfg = json!({ "plugins": { "repeat-guard": { "thresholds": [2, 3], "arguments_preview_chars": 13 } } });
        let h = env.host().faux(script).config(cfg).no_session().build().await;
        // the detailed reminder fires at the 3rd call; its preview keeps 13 code points of
        // `{"path":"日本語のパス🙂🙂"}` (19 in all) — a byte cut would split 本 in half
        let res = h.prompt("look around", json!({})).await.unwrap();
        let msgs = serde_json::to_string(&res["messages"]).unwrap();
        assert!(msgs.contains(r#"- arguments: {\"path\":\"日本語の… (+6 more chars)"#), "{msgs}");
        h.shutdown().await;
    })
    .await
}

/// SPEC §3.6 part four: a real `mare` killed while a model request is in flight; the resumed
/// retry reuses the stable request id, so the crash guard counts the crash (the old fingerprint
/// from the history tail changed once `aborted` was appended, and never accumulated).
#[tokio::test]
async fn a_request_interrupted_by_a_crash_is_retried_with_the_same_id_and_counted() {
    local(async {
        let env = TestEnv::new().await;
        let slow = env.cwd.join("slow.json");
        std::fs::write(&slow, json!([{ "text": "x".repeat(40_000), "delay_ms": 10 }]).to_string()).unwrap();
        let mut child = std::process::Command::new(mare_bin())
            .args(["--yolo", "--model", "faux/echo", "-p", "go"])
            .env("MARE_HOME", env.home.path())
            .env("MARE_FAUX_SCRIPT", &slow)
            .current_dir(&env.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // wait until the request marker is on disk and the crash guard marks it in flight
        let guard = env.home.path().join("state/crash-guard.json");
        let t0 = std::time::Instant::now();
        let id = loop {
            if let Ok(g) = std::fs::read_to_string(&guard)
                && let Some(i) = g.find("\"req:")
            {
                break g[i + 5..].split('"').next().unwrap().to_string();
            }
            assert!(child.try_wait().unwrap().is_none(), "mare exited before the request was in flight");
            // a ceiling only (a debug build starting under a loaded machine takes tens of seconds);
            // the marker is the condition
            assert!(t0.elapsed() < std::time::Duration::from_secs(100), "the request never got in flight");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        child.kill().unwrap(); // SIGKILL mid-request: no cleanup
        child.wait().unwrap();

        let h = env.host().faux(json!([{ "text": "recovered" }])).resume().build().await;
        expose(&h);
        exec(
            &h,
            r#"local orig = mare.crash.begin
               mare.crash.begin = function(fp) local n = orig(fp) FP, CRASHES = fp, n return n end"#,
        )
        .await;
        let pending: String = eval(&h, "local p = A:pending_request(nil) return p and p.id or ''").await;
        assert_eq!(pending, id, "resume picks up the interrupted request");
        let res: String = eval(&h, "local r = A:continue(nil) return tostring(r.error)").await;
        assert_eq!(res, "nil", "the retry succeeded");
        let (fp, crashes): (String, i64) = eval(&h, "return FP, CRASHES").await;
        assert_eq!(fp, format!("req:{id}"), "the retry reuses the request id");
        assert_eq!(crashes, 1, "the crash counts toward the limit");
        let path: String = eval(&h, "return S:info(nil).path").await;
        h.shutdown().await;
        let raw = std::fs::read_to_string(path).unwrap();
        assert!(raw.contains(r#""kind":"agent/request-aborted""#), "the interrupted attempt is recorded");
        assert!(raw.contains(r#""attempt":1"#), "the attempt count is persisted before the retry");
        assert!(!raw.contains("xxxxxxxx"), "no streamed partial reply was written");
    })
    .await
}

#[tokio::test]
async fn fallback_rebuilds_dynamic_tool_declarations_for_the_actual_model() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).config(json!({ "fallback_models": ["r7-middle/m", "r7-fallback/m"] })).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, r#"RAN, FALLBACKS, MIDDLE_TYPE, SEEN_TYPE, SEEN_FALLBACK_ONLY, SEEN_PRIMARY_ONLY = 0, 0, '', '', false, false
            L:register_provider(C, { name = "r7-primary", is_configured = function() return true end,
                models = { { id = "m", context_window = 100000, max_output = 4096 } },
                stream = function() error({ message = "quota exhausted", kind = "quota", retryable = false }) end })
            L:register_provider(C, { name = "r7-middle", is_configured = function() return true end,
                models = { { id = "m", context_window = 100000, max_output = 4096 } },
                stream = function(req)
                    for _, tool in ipairs(req.tools) do if tool.name == "dynamic_fallback" then MIDDLE_TYPE = tool.parameters.properties.v.type end end
                    error({ message = "quota exhausted", kind = "quota", retryable = false })
                end })
            L:register_provider(C, { name = "r7-fallback", is_configured = function() return true end,
                models = { { id = "m", context_window = 100000, max_output = 4096,
                    params = { custom = { default = true, wire = { responses = function(req) req.test = true end } } } } },
                stream = function(req)
                    assert(type(req.model.params.custom.wire.responses) == "function")
                    FALLBACKS = FALLBACKS + 1
                    if FALLBACKS == 1 then
                        for _, tool in ipairs(req.tools) do
                            if tool.name == "dynamic_fallback" then SEEN_TYPE = tool.parameters.properties.v.type end
                            if tool.name == "fallback_only" then SEEN_FALLBACK_ONLY = true end
                            if tool.name == "primary_only" then SEEN_PRIMARY_ONLY = true end
                        end
                        return { role = "assistant", stop_reason = "tool_use", content = { { type = "tool_call", id = "fallback-call", name = "dynamic_fallback", arguments = { v = "hello" } } } }
                    end
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } }
                end })
            T:register(C, "dynamic_fallback", { description = "probe", parameters = function(model)
                return { type = "object", properties = { v = { type = model.provider == "r7-primary" and "integer" or model.provider == "r7-middle" and "boolean" or "string" } }, required = { "v" } }
            end, execute = function(a) RAN = RAN + 1 return "ran:" .. a.v end })
            T:register(C, "fallback_only", { description = "probe", enabled = function(m) return m.provider == "r7-fallback" end,
                parameters = { type = "object" }, execute = function() return "ok" end })
            T:register(C, "primary_only", { description = "probe", enabled = function(m) return m.provider == "r7-primary" end,
                parameters = { type = "object" }, execute = function() return "ok" end })
            L:set_model(nil, "r7-primary/m", { save = false })"#).await;
        let result = h.prompt("go", json!({})).await.unwrap();
        let (middle, kind, fallback, primary, ran): (String, String, bool, bool, i64) = eval(&h, "return MIDDLE_TYPE, SEEN_TYPE, SEEN_FALLBACK_ONLY, SEEN_PRIMARY_ONLY, RAN").await;
        assert_eq!((middle.as_str(), kind.as_str(), fallback, primary, ran), ("boolean", "string", true, false, 1), "{result}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn dynamic_declarations_follow_same_ref_model_changes_between_turns() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, r#"TURNS, RAN = 0, 0
            SEEN, REQUEST_DEFS = {}, {}
            L:register_provider(C, { name = "same-ref", is_configured = function() return true end,
                models = { { id = "m", context_window = 100000, max_output = 4096, choice = { kind = "integer" },
                    params = { custom = { default = true, wire = { responses = function() end } } } } },
                stream = function(req)
                    TURNS = TURNS + 1
                    assert(type(req.model.params.custom.wire.responses) == "function")
                    for _, tool in ipairs(req.tools) do
                        if tool.name == "same_ref_probe" then SEEN[TURNS] = tool.parameters.properties.v.type end
                    end
                    if TURNS == 1 then
                        return { role = "assistant", stop_reason = "tool_use", content = { { type = "tool_call", id = "change", name = "change_model", arguments = {} } } }
                    elseif TURNS == 2 then
                        return { role = "assistant", stop_reason = "tool_use", content = { { type = "tool_call", id = "probe", name = "same_ref_probe", arguments = { v = "hello" } } } }
                    end
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } }
                end })
            T:register(C, "change_model", { parameters = { type = "object" }, execute = function()
                L:current(nil).choice.kind = "string"
                return "changed"
            end })
            T:register(C, "same_ref_probe", { parameters = function(model)
                return { type = "object", properties = { v = { type = model.choice.kind } }, required = { "v" } }
            end, execute = function(a) RAN = RAN + 1 return a.v end })
            C:on("request/build", function(req) REQUEST_DEFS[#REQUEST_DEFS + 1] = req.tools return req end)
            L:set_model(nil, "same-ref/m", { save = false })"#).await;
        let result = h.prompt("go", json!({})).await.unwrap();
        let (first, second, third, rebuilt, reused, ran): (String, String, String, bool, bool, i64) =
            eval(&h, "return SEEN[1], SEEN[2], SEEN[3], REQUEST_DEFS[1] ~= REQUEST_DEFS[2], REQUEST_DEFS[2] == REQUEST_DEFS[3], RAN").await;
        assert_eq!((first.as_str(), second.as_str(), third.as_str(), rebuilt, reused, ran), ("integer", "string", "string", true, true, 1), "{result}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn fallback_request_hook_cannot_change_model_after_declarations() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).config(json!({ "fallback_models": ["guard-fallback/m"] })).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, r#"SENT = 0
            L:register_provider(C, { name = "guard-primary", is_configured = function() return true end,
                models = { { id = "m", context_window = 100000, max_output = 4096 } },
                stream = function() error({ message = "quota exhausted", kind = "quota", retryable = false }) end })
            L:register_provider(C, { name = "guard-fallback", is_configured = function() return true end,
                models = { { id = "m", context_window = 100000, max_output = 4096 } },
                stream = function() SENT = SENT + 1 return { role = "assistant", stop_reason = "stop", content = {} } end })
            C:on("request/build", function(req) if req.model.provider == "guard-fallback" then req.model.id = "changed" end return req end)
            L:set_model(nil, "guard-primary/m", { save = false })"#).await;
        let result = h.prompt("go", json!({})).await.unwrap();
        assert_eq!(eval::<i64>(&h, "return SENT").await, 0, "{result}");
        assert_eq!(eval::<String>(&h, "return L:resolve(nil, 'guard-fallback/m').id").await, "m", "fallback hook mutated the shared model");
        assert!(result.to_string().contains("changed the fallback model"), "{result}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn faux_provider_rejects_missing_and_non_object_tool_arguments() {
    local(async {
        for (label, arguments) in [
            ("missing", None), ("false", Some(json!(false))), ("null", Some(json!(null))),
            ("array", Some(json!([]))), ("string", Some(json!("{}"))),
        ] {
            let env = TestEnv::new().await;
            let mut call = json!({"name":"root_args_probe"});
            if let Some(value) = arguments { call["arguments"] = value; }
            let script = json!([{ "tool_calls": [call] }, { "text":"done" }]);
            let h = env.host().config(json!({ "model":"faux/echo", "plugins": { "provider-faux": { "script_json": script.to_string() } } })).no_session().build().await;
            expose(&h);
            exec(&h, r#"RAN, VOTES = 0, 0
                T:register(C, "root_args_probe", { description = "probe", parameters = { type = "object" }, execute = function() RAN = RAN + 1 return "ran" end })
                C:on("tool/before", function(call) if call.name == "root_args_probe" then VOTES = VOTES + 1 end end)"#).await;
            let result = h.prompt("go", json!({})).await.unwrap();
            let (ran, votes): (i64, i64) = eval(&h, "return RAN, VOTES").await;
            assert_eq!((ran, votes), (0, 0), "{label}: {result}");
            assert!(result.to_string().contains("arguments"), "{label}: {result}");
            h.shutdown().await;
        }
    }).await
}

#[tokio::test]
async fn primary_request_hook_cannot_change_or_mutate_shared_model() {
    local(async {
        for replace in [false, true] {
            let env = TestEnv::new().await;
            let h = env.host().faux(json!([])).no_session().build().await;
            expose(&h);
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "REPLACE", replace);
            exec(&h, r#"SENT = 0
                L:register_provider(C, { name = "guard-main", is_configured = function() return true end,
                    models = { { id = "m", context_window = 100000, max_output = 4096 } },
                    stream = function() SENT = SENT + 1 return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } } end })
                C:on("request/build", function(req)
                    if REPLACE then req.model = { id = "changed", provider = "guard-main", ref = "guard-main/m", context_window = 100000, max_output = 4096 }
                    else req.model.id = "changed" end
                    return req
                end)
                L:set_model(nil, "guard-main/m", { save = false })"#).await;
            let result = h.prompt("go", json!({})).await.unwrap();
            assert_eq!(eval::<i64>(&h, "return SENT").await, 0, "replace={replace}: {result}");
            assert_eq!(eval::<String>(&h, "return L:resolve(nil, 'guard-main/m').id").await, "m", "replace={replace}");
            assert!(result.to_string().contains("changed the request model"), "{result}");
            h.shutdown().await;
        }
    }).await
}

#[tokio::test]
async fn primary_model_snapshot_preserves_function_valued_parameter_rules() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, r#"SENT = 0
            L:register_provider(C, { name = "model-functions", is_configured = function() return true end,
                models = { { id = "m", context_window = 100000, max_output = 4096, extra_array = mare.json.array(),
                    params = { custom = { default = true, wire = { responses = function(req) req.test = true end } } } } },
                stream = function(req)
                    assert(type(req.model.params.custom.wire.responses) == "function")
                    assert(mare.json.encode(req.model.extra_array) == "[]")
                    SENT = SENT + 1 return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } } }
                end })
            L:set_model(nil, "model-functions/m", { save = false })"#).await;
        let result = h.prompt("go", json!({})).await.unwrap();
        assert_eq!(eval::<i64>(&h, "return SENT").await, 1, "{result}");
        assert_eq!(result["text"], "done", "{result}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn faux_provider_rejects_script_table_configuration_with_diagnostic() {
    local(async {
        let env = TestEnv::new().await;
        let builder = env
            .host()
            .config(json!({"model":"faux/echo", "plugins":{"provider-faux":{"script":[{"text":"ok"}]}}}))
            .no_session();
        let h = mare_host::Host::new(builder.opts).await.unwrap();
        let failures: String = eval(&h, "return mare.json.encode(mare.plugins.failures())").await;
        assert!(failures.contains("provider-faux") && failures.contains("script_json"), "{failures}");
        let result = h.prompt("go", json!({})).await.unwrap();
        assert!(result["error"].is_string(), "{result}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn durable_queue_atomic_consume_survives_restart_and_append_failure() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        exec(&h, r#"
            A:follow_up(nil, 'queued', {images={{type='image',data='AQID',mime_type='image/png'}}})
            local q = A:queued(nil)
            QUEUE_ID = q.follow[1].id
            assert(type(QUEUE_ID)=='string')
            -- The actual loop now commits consumption with its user message atomically.
            -- Before that boundary, the accepted complete entry remains pending.
            assert(#A:queued(nil).follow==1)
            for _,message in ipairs(A:messages(nil)) do assert(message._queue_id~=QUEUE_ID) end
        "#).await;
        h.shutdown().await;
        let h = env.host().faux(json!([{ "text": "done" }])).resume().build().await;
        expose(&h);
        let (count, text, image): (i64, String, String) = eval(&h, "local q=A:queued(nil).follow; return #q,q[1].text,q[1].images[1].data").await;
        assert_eq!((count,text,image),(1,"queued".into(),"AQID".into()));
        exec(&h, r#"
            FAIL_QUEUE_APPEND=true
            C:on('session/commit-ready',function(e) if FAIL_QUEUE_APPEND and #e.messages>0 then return {decision='deny',reason='injected queue append failure'} end end,{priority=1000})
        "#).await;
        let result = h.prompt("trigger", json!({})).await.unwrap();
        assert!(result["error"].is_string(), "{result}");
        h.shutdown().await;
        let h = env.host().faux(json!([{ "text": "done" }])).resume().build().await;
        expose(&h);
        let count: i64 = eval(&h,"return #A:queued(nil).follow").await;
        assert_eq!(count,1,"failed message append must retain durable input");
        let result = h.prompt("retry",json!({})).await.unwrap();
        assert!(result["error"].is_null(),"{result}");
        h.shutdown().await;
        let h = env.host().faux(json!([])).resume().build().await;
        expose(&h);
        let (queued, delivered): (i64,i64) = eval(&h,"local n=0; for _,m in ipairs(A:messages(nil)) do if m._queue_id then n=n+1 end end; return #A:queued(nil).follow,n").await;
        assert_eq!((queued,delivered),(0,1),"committed input must not reappear after restart");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn durable_queue_rejects_unacknowledged_enqueue() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        exec(&h,"C:on('session/commit-ready',function() return {decision='deny',reason='injected queue failure'} end,{priority=1000})").await;
        let (ok,error,count): (bool,String,i64) = eval(&h,"local ok,err=pcall(function() A:follow_up(nil,'must reject') end); return ok,tostring(err),#A:queued(nil).follow").await;
        assert!(!ok && error.contains("injected queue failure"),"{error}");
        assert_eq!(count,0);
        exec(&h, "C:on('agent/start',function() REJECTED=A:prompt(nil,'busy reject') end)").await;
        let _ = h.prompt("start",json!({})).await.unwrap();
        let (queued,error): (bool,String) = eval(&h,"return REJECTED.queued==true,tostring(REJECTED.error)").await;
        assert!(!queued && error.contains("injected queue failure"),"{error}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn frontend_queue_acknowledges_errors_and_returns_cancelled_inputs() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        h.follow_up_with("recover me", json!({"images":[{"type":"image","mime":"image/png","data":"bytes"}]}))
            .await
            .unwrap();
        let reply = h.abort_with_inputs().await.unwrap();
        assert_eq!(reply["cancelled"][0]["text"], "recover me");
        assert_eq!(reply["cancelled"][0]["images"][0]["data"], "bytes");
        exec(&h, "C:on('session/commit-ready', function() return {decision='deny',reason='frontend disk failure'} end,{priority=1000})").await;
        let err = h.follow_up("must reject").await.unwrap_err();
        assert!(err.to_string().contains("frontend disk failure"), "{err}");
        assert!(h.steer("must reject too").await.is_err());
        let pending: i64 = eval(&h, "return #A:queued(nil).follow + #A:queued(nil).steer").await;
        assert_eq!(pending, 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn frontend_queue_rejects_missing_or_invalid_acknowledgements() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        exec(
            &h,
            r#"
            REPLY = {}
            C:on('frontend/follow-up', function() return REPLY end, {priority=1000})
            C:on('frontend/abort', function() return REPLY end, {priority=1000})
        "#,
        )
        .await;
        for reply in [
            "{}",
            "false",
            "{ok=true}",
            "{ok=true,cancelled={}}",
            "{ok=true,cancelled=mare.json.array({{text='missing id'}})}",
        ] {
            exec(&h, &format!("REPLY={reply}")).await;
            assert!(h.follow_up("must reject").await.is_err(), "accepted {reply}");
            assert!(h.abort_with_inputs().await.is_err(), "accepted {reply}");
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn durable_queue_recovery_reads_claims_before_compaction_tail() {
    local(async {
        let env = TestEnv::new().await;
        let mut committed = msg("delivered",None,"user","already delivered");
        committed["queue_id"] = json!("done-id");
        env.write_session("queue-before-compaction.jsonl",&[
            committed,
            json!({"type":"custom","kind":"agent/queue","data":{"steer":[],"follow":[{"id":"done-id","text":"already delivered"},{"id":"pending-id","text":"still pending"}]}}),
            msg("kept",Some("delivered"),"assistant","retained"),
            json!({"type":"compaction","id":"compact","parent":"kept","summary":"summary","first_kept":"kept"}),
        ]);
        let h = env.host().faux(json!([])).resume().build().await;
        expose(&h);
        let (count,text): (i64,String) = eval(&h,"local q=A:queued(nil).follow; return #q,q[1] and q[1].text or ''").await;
        assert_eq!((count,text),(1,"still pending".into()),"replay must retain pending input and suppress committed input across compaction");
        h.shutdown().await;
    }).await
}

/// Refusing a durable queue clear must retain the complete entries and must not transfer a
/// partial draft to the frontend; a successful retry returns every original attachment.
#[tokio::test]
async fn abort_queue_write_failure_retains_full_inputs() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        h.prompt("initial", json!({})).await.unwrap();
        exec(&h, r#"
            A:steer(nil, "one [Image #1]", {images={{type="image",mime="image/png",data="first",metadata={source="one"}}},image_markers={{text="[Image #1]",offset=4}}})
            A:follow_up(nil, "two [Image #1]", {images={{type="image",mime="image/gif",data="second",metadata={source="two"}}},image_markers={{text="[Image #1]",offset=4}}})
            BEFORE_ABORT = mare.json.encode(A:queued(nil))
            REJECT_QUEUE = true
            C:on("session/commit-ready", function() if REJECT_QUEUE then return {decision="deny",reason="queue clear refused"} end end, {priority=1000})
            EDITOR_CALLS = 0
            mare.ui.connected = function() return true end
            mare.ui.set_editor = function(text, opts) EDITOR_CALLS=EDITOR_CALLS+1; EDITOR_TEXT=text; EDITOR_IMAGES=opts.images end
        "#).await;
        let (ok, error, unchanged, calls): (bool, String, bool, i64) = eval(&h, r#"
            local ok, err = pcall(A.abort, A, nil)
            return ok, tostring(err), BEFORE_ABORT == mare.json.encode(A:queued(nil)), EDITOR_CALLS
        "#).await;
        assert!(!ok);
        assert!(error.contains("queue clear refused"), "{error}");
        assert!(unchanged, "failed clear must retain stable identities and all nested attachment fields");
        assert_eq!(calls, 0, "no editor transfer before durable clear succeeds");
        let encoded: String = eval(&h, r#"
            REJECT_QUEUE = false
            local entries = A:abort(nil)
            return mare.json.encode({entries=entries, images=EDITOR_IMAGES, text=EDITOR_TEXT, calls=EDITOR_CALLS, pending=#A:queued(nil).steer + #A:queued(nil).follow})
        "#).await;
        let result: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(result["entries"].as_array().unwrap().len(), 2);
        assert_eq!(result["images"], json!([
            {"type":"image","mime":"image/png","data":"first","metadata":{"source":"one"}},
            {"type":"image","mime":"image/gif","data":"second","metadata":{"source":"two"}},
        ]));
        assert_eq!(result["text"], "one [Image #1]\n\ntwo [Image #2]");
        assert_eq!(result["calls"], 1);
        assert_eq!(result["entries"][0]["images"][0], result["images"][0]);
        assert_eq!(result["entries"][1]["images"][0], result["images"][1]);
        assert_eq!(result["pending"], 0);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn abort_cancels_active_token_even_when_queue_clear_is_refused() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        let result: (bool, bool, i64) = eval(&h, r#"
            local state={steer={},follow={{id='pending',text='keep'}},token=mare.task.token()}
            local service
            local ctx={on=function() end,on_dispose=function() end,with_service=function() end,provide=function(_,_,s) service=s end}
            require('agent.service')({ctx=ctx,cfg={},A=state,persist={},inputs={mutate=function() error('disk failure') end},loop={}})
            local ok=pcall(service.abort,service,nil)
            return ok,state.token:is_cancelled(),#state.follow
        "#).await;
        assert_eq!(result, (false, true, 1));
        h.shutdown().await;
    }).await
}

#[tokio::test]

async fn refused_tool_still_reports_a_model_visible_terminal_result() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "probe_refusal", "arguments": {} }] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"RAN = false
            T:register(C, "probe_refusal", { parameters = { type = "object" },
              execute = function() RAN = true; return "ran" end })
            C:on("tool/before", function(call)
              if call.name == "probe_refusal" then return {decision = "deny", reason = "test refusal"} end
            end)"#,
        )
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
        h.kernel.add_tap(tx);
        let res = h.prompt("go", json!({})).await.unwrap();
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        let item = events.iter().find(|e| e.name == "agent/tool-result").unwrap();
        assert_eq!(item.payload["result_status"], "denied");
        assert_eq!(item.payload["execution_status"], "unknown");
        assert_eq!(item.payload["call"]["id"], item.payload["message"]["tool_call_id"]);
        assert!(!events.iter().any(|e| e.name == "agent/tool-end"));
        assert!(!eval::<bool>(&h, "return RAN").await);
        assert!(res["error"].is_null(), "{res}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn cancelled_tool_result_does_not_claim_execution_state() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([{ "tool_calls": [{ "name": "slow_result_probe", "arguments": {} }] }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"STARTED = false
            T:register(C, "slow_result_probe", { parameters = { type = "object" },
              execute = function() STARTED = true; mare.task.sleep(60000); return "done" end })"#,
        )
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
        h.kernel.add_tap(tx);
        let other = h.clone();
        let run = tokio::task::spawn_local(async move { other.prompt("go", json!({})).await.unwrap() });
        wait_until(60, "tool to start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return STARTED").await }
        })
        .await;
        h.abort().await.unwrap();
        let res = tokio::time::timeout(std::time::Duration::from_secs(10), run).await.unwrap().unwrap();
        assert_eq!(res["error"], "aborted", "{res}");
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        let item = events.iter().find(|e| e.name == "agent/tool-result").unwrap();
        assert_eq!(item.payload["result_status"], "cancelled");
        assert_eq!(item.payload["execution_status"], "unknown");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn real_faux_tool_events_can_be_strictly_serialized() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "alpha").unwrap();
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "a.txt" } }] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
        let failure = h.kernel.add_reliable_tap(
            tx,
            1 << 20,
            1 << 20,
            std::sync::Arc::new(|e| mare_protocol::headless::is_public(e).then_some(true)),
        );
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert!(failure.borrow().is_none(), "{:?}", *failure.borrow());
        let catalog = mare_protocol::schema();
        let mut names = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            mare_protocol::events::validate_builtin(&ev.event.name, &ev.event.payload)
                .unwrap_or_else(|e| panic!("{}: {e}: {}", ev.event.name, ev.event.payload));
            if ev.event.name == "agent/tool-result" {
                crate::suite::tool_result_schema::assert_valid_tool_result_payload(&catalog, &ev.event.payload);
            }
            names.push(ev.event.name);
        }
        for name in [
            "agent/start",
            "agent/turn-start",
            "agent/stream",
            "agent/message-start",
            "agent/message-update",
            "agent/message",
            "agent/message-end",
            "agent/tool-start",
            "agent/tool-end",
            "agent/tool-result",
            "agent/turn-end",
            "agent/end",
            "hook/start",
            "hook/end",
            "usage/changed",
        ] {
            assert!(names.iter().any(|n| n == name), "missing {name}: {names:?}");
        }
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn message_and_hook_lifecycle_events_emit_in_order_with_valid_payloads() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "alpha").unwrap();
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "a.txt" } }] },
            { "text": "hello world from faux stream" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"
            MSG_SEQ = {}
            HOOK_EVENTS = {}
            C:on("agent/message-start", function(ev)
                MSG_SEQ[#MSG_SEQ + 1] = { kind = "start", role = ev.message and ev.message.role }
            end)
            C:on("agent/message-update", function(ev)
                MSG_SEQ[#MSG_SEQ + 1] = { kind = "update", role = ev.message and ev.message.role, etype = ev.event and ev.event.type }
            end)
            C:on("agent/message", function(ev)
                MSG_SEQ[#MSG_SEQ + 1] = { kind = "message", role = ev.message and ev.message.role }
            end)
            C:on("agent/message-end", function(ev)
                MSG_SEQ[#MSG_SEQ + 1] = { kind = "end", role = ev.message and ev.message.role }
            end)
            C:on("hook/start", function(ev)
                HOOK_EVENTS[#HOOK_EVENTS + 1] = { kind = "start", id = ev.id, event = ev.event, plugin = ev.plugin, mode = ev.mode }
            end)
            C:on("hook/end", function(ev)
                HOOK_EVENTS[#HOOK_EVENTS + 1] = { kind = "end", id = ev.id, event = ev.event, plugin = ev.plugin, mode = ev.mode, status = ev.status, duration_ms = ev.duration_ms }
            end)
            C:on("tool/before", function() return "allow" end)
            "#,
        )
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
        let failure = h.kernel.add_reliable_tap(
            tx,
            1 << 20,
            1 << 20,
            std::sync::Arc::new(|e| mare_protocol::headless::is_public(e).then_some(true)),
        );
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert!(failure.borrow().is_none(), "{:?}", *failure.borrow());

        let mut tapped = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            mare_protocol::events::validate_builtin(&ev.event.name, &ev.event.payload)
                .unwrap_or_else(|e| panic!("{}: {e}: {}", ev.event.name, ev.event.payload));
            tapped.push(ev.event);
        }

        // Verify message lifecycle ordering on tapped public stream:
        // start -> (updates for streaming assistant) -> message -> end, balanced starts and ends.
        let msg_events: Vec<_> = tapped
            .iter()
            .filter(|e| matches!(e.name.as_str(), "agent/message-start" | "agent/message-update" | "agent/message" | "agent/message-end"))
            .collect();
        let starts = msg_events.iter().filter(|e| e.name == "agent/message-start").count();
        let ends = msg_events.iter().filter(|e| e.name == "agent/message-end").count();
        let updates = msg_events.iter().filter(|e| e.name == "agent/message-update").count();
        assert!(starts >= 4, "expected user + assistant(tool) + tool_result + assistant(text) starts: {msg_events:?}");
        assert_eq!(starts, ends, "message-start and message-end must balance: {msg_events:?}");
        assert!(updates >= 1, "expected at least one agent/message-update during stream: {msg_events:?}");
        let mut depth = 0i32;
        for ev in &msg_events {
            match ev.name.as_str() {
                "agent/message-start" => {
                    assert_eq!(depth, 0, "nested message-start before previous message-end: {msg_events:?}");
                    depth += 1;
                }
                "agent/message-update" | "agent/message" => {
                    assert_eq!(depth, 1, "{} outside active message lifecycle: {msg_events:?}", ev.name);
                }
                "agent/message-end" => {
                    assert_eq!(depth, 1, "message-end without active message-start: {msg_events:?}");
                    depth -= 1;
                }
                _ => {}
            }
        }
        assert_eq!(depth, 0);

        // Verify Lua listeners saw the same message lifecycle and balanced hook/start <-> hook/end.
        let lua_msg_count: usize = eval(&h, "return #MSG_SEQ").await;
        assert!(lua_msg_count >= starts * 3);

        let hook_events: Vec<_> = tapped.iter().filter(|e| matches!(e.name.as_str(), "hook/start" | "hook/end")).collect();
        assert!(!hook_events.is_empty(), "expected hook/start and hook/end events");
        let mut open_hooks = std::collections::HashMap::new();
        let mut completed_hooks = 0usize;
        let mut saw_policy = false;
        let mut saw_waterfall = false;
        for ev in &hook_events {
            let target = ev.payload["event"].as_str().unwrap();
            assert!(!matches!(target, "hook/start" | "hook/end"), "hook lifecycle must not recurse: {ev:?}");
            let id = ev.payload["id"].as_str().unwrap().to_string();
            let mode = ev.payload["mode"].as_str().unwrap();
            if mode == "policy" && target == "tool/before" {
                saw_policy = true;
            }
            if mode == "waterfall" {
                saw_waterfall = true;
            }
            if ev.name == "hook/start" {
                assert!(open_hooks.insert(id, (target.to_string(), mode.to_string())).is_none());
            } else {
                let (exp_target, exp_mode) = open_hooks.remove(&id).expect("hook/end without matching hook/start");
                assert_eq!(exp_target, target);
                assert_eq!(exp_mode, mode);
                assert!(ev.payload["duration_ms"].as_f64().is_some_and(|d| d >= 0.0));
                completed_hooks += 1;
            }
        }
        assert!(open_hooks.is_empty(), "unclosed hook/start events: {open_hooks:?}");
        assert!(completed_hooks >= 2 && saw_policy && saw_waterfall, "hooks={completed_hooks} policy={saw_policy} waterfall={saw_waterfall}");
        h.shutdown().await;
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn background_job_uses_private_handle_and_public_json_events() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "JOBS", h.service_table("jobs").unwrap());
		exec(
			&h,
			"SAW_HANDLE = false; C:on_local('jobs/internal-changed', function(e) SAW_HANDLE = type(e.job.handle.wait) == 'function' end)",
		)
		.await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let failure = h.kernel.add_reliable_tap(
            tx,
            65536,
            65536,
			std::sync::Arc::new(|event| matches!(event, "jobs/changed" | "jobs/internal-changed").then_some(true)),
        );
        exec(&h, r#"JOBS:start(nil, {cmd = "true", kind = "test"})"#).await;
        assert!(failure.borrow().is_none(), "{:?}", *failure.borrow());
        let event = rx.recv().await.unwrap().event;
        assert_eq!(event.name, "jobs/changed");
        assert_eq!(event.payload["job"]["kind"], "test");
        assert!(event.payload["job"].get("handle").is_none());
		assert!(rx.try_recv().is_err(), "process-local job event leaked to a frontend tap");
		assert!(eval::<bool>(&h, "return SAW_HANDLE").await);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn non_json_public_plugin_extension_fails_its_subscription() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut failure = h.kernel.add_reliable_tap(
            tx,
            65536,
            65536,
            std::sync::Arc::new(|name| (name == "myplugin/event").then_some(true)),
        );
        exec(&h, r#"C:emit("myplugin/event", { extra = { answer = 42 }, kept = "value" })"#).await;
        let good = rx.recv().await.unwrap().event;
        assert_eq!(good.payload["extra"]["answer"], 42);
        assert_eq!(good.payload["kept"], "value");
        exec(&h, r#"C:emit("myplugin/event", { extra = function() end, kept = "value" })"#).await;
        tokio::time::timeout(std::time::Duration::from_secs(1), failure.changed()).await.unwrap().unwrap();
        assert!(failure.borrow().as_deref().unwrap().contains("conversion"));
        assert!(rx.recv().await.is_none());
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn model_changed_is_json_and_model_routes_stay_process_local() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"SAW_MAPPING = false
			C:on_local("llm/model-changed", function(e)
              if e.model.provider == "map-probe" then
                SAW_MAPPING = type(e.model.params.custom.wire.responses) == "function"
              end
            end)
            L:register_provider(C, { name = "map-probe", is_configured = function() return true end,
              models = { { id = "m", context_window = 100000, max_output = 4096,
                extra = "kept", params = { custom = { default = true,
                  wire = { responses = function() end, chat = { ["custom"] = "$value" } },
                  options = { { value = "one", wire = { responses = function() end, chat = { x = true } } } } } } } },
              stream = function() return {role = "assistant", stop_reason = "stop", content = {}} end })"#,
        )
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let failure = h.kernel.add_reliable_tap(
            tx,
            65536,
            65536,
            std::sync::Arc::new(|name| matches!(name, "model/changed" | "llm/model-changed").then_some(true)),
        );
        exec(&h, r#"L:set_model(nil, "map-probe/m", {save = false})"#).await;
        assert!(failure.borrow().is_none(), "{:?}", *failure.borrow());
        let event = rx.recv().await.unwrap().event;
        mare_protocol::events::validate_builtin(&event.name, &event.payload).unwrap();
        assert_eq!(event.payload["ref"], "map-probe/m");
        assert_eq!(event.payload["provider"], "map-probe");
        assert_eq!(event.payload["id"], "m");
        assert!(event.payload.get("model").is_none());
        assert!(rx.try_recv().is_err(), "process-local model event leaked to a frontend tap");
        assert!(eval::<bool>(&h, "return SAW_MAPPING").await);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn exception_fallback_has_an_empty_messages_array() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "unused" }])).no_session().build().await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
        h.kernel.add_tap(tx);
        let result = h.prompt("go", json!({"messages": 42})).await.unwrap();
        assert!(result["error"].is_string(), "{result}");
        let mut end = None;
        while let Ok(ev) = rx.try_recv() {
            if ev.name == "agent/end" {
                end = Some(ev.payload);
            }
        }
        let end = end.expect("missing agent/end");
        assert_eq!(end["messages"], json!([]), "{end}");
        mare_protocol::events::validate_builtin("agent/end", &end).unwrap();
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn concurrent_inbox_acceptance_is_ordered_and_broadcast_to_all_observers() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        let (first, second, detached, observers): (bool, bool, bool, i64) = eval(
            &h,
            r#"
            local entered_tx,entered_rx=mare.task.channel()
            local release_tx,release_rx=mare.task.channel()
            local done_tx,done_rx=mare.task.channel()
            local gate=true
            C:on('session/commit-ready',function(event)
                if gate and #event.inbox.follow==1 then
                    gate=false
                    entered_tx:send(true)
                    release_rx:recv()
                end
            end)
            local notifications=0
            C:on('agent/queue',function() notifications=notifications+1; return true end,{priority=1000})
            C:on('agent/queue',function() notifications=notifications+1 end,{priority=-1000})
            local a=mare.task.spawn(function() done_tx:send(pcall(A.follow_up,A,nil,'A')) end)
            entered_rx:recv()
            local started_tx,started_rx=mare.task.channel()
            local b=mare.task.spawn(function() started_tx:send(true); done_tx:send(pcall(A.follow_up,A,nil,'B')) end)
            started_rx:recv()
            release_tx:send(true)
            local first,second=done_rx:recv(),done_rx:recv()
            a:wait();b:wait()
            local q=A:queued(nil)
            q.follow[1].text='mutated external snapshot'
            table.remove(q.follow,2)
            local real=A:queued(nil)
            return first,second,#real.follow==2 and real.follow[1].text=='A' and real.follow[2].text=='B',notifications
        "#,
        )
        .await;
        assert!(first && second);
        assert!(detached, "external queue snapshots must not mutate authoritative entries");
        assert_eq!(observers, 4, "both observers see both committed changes despite return true");
        h.shutdown().await;
        let h = env.host().resume().build().await;
        expose(&h);
        let texts: String = eval(&h, "local q=A:queued(nil).follow; return q[1].text..','..q[2].text").await;
        assert_eq!(texts, "A,B", "both confirmed inputs survive restart in order");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn abort_during_input_commit_returns_the_uncommitted_image_once() {
    local(async {
        let env=TestEnv::new().await;
        let h=env.host().faux(json!([{"text":"done"}])).build().await;
        expose(&h);
        let result: String=eval(&h,r#"
            A:follow_up(nil,'image waiting',{images={{type='image',mime='image/png',data='AQID'}}})
            local blocked_tx,blocked_rx=mare.task.channel()
            local release_tx,release_rx=mare.task.channel()
            C:on('session/commit-ready',function(event)
                if #event.messages>0 then blocked_tx:send(true);release_rx:recv() end
            end)
            local run=mare.task.spawn(function() A:prompt(nil,'trigger') end)
            blocked_rx:recv()
            local started_tx,started_rx=mare.task.channel()
            local reply_tx,reply_rx=mare.task.channel()
            local abort=mare.task.spawn(function() started_tx:send(true);reply_tx:send(A:abort(nil)) end)
            started_rx:recv()
            release_tx:send(true)
            local entries=reply_rx:recv()
            abort:wait();run:wait()
            local delivered=0
            for _,message in ipairs(A:messages(nil)) do if message._queue_id then delivered=delivered+1 end end
            return mare.json.encode({entries=entries,delivered=delivered,pending=#A:queued(nil).follow})
        "#).await;
        let result: serde_json::Value=serde_json::from_str(&result).unwrap();
        assert_eq!(result["entries"].as_array().unwrap().len(),1);
        assert_eq!(result["entries"][0]["images"][0]["data"],"AQID");
        assert_eq!(result["delivered"],0,"cancelled candidate must never append after abort");
        assert_eq!(result["pending"],0);
        h.shutdown().await;
        let h=env.host().resume().build().await;
        expose(&h);
        let (queued,delivered):(i64,i64)=eval(&h,"local n=0;for _,m in ipairs(A:messages(nil)) do if m._queue_id then n=n+1 end end;return #A:queued(nil).follow,n").await;
        assert_eq!((queued,delivered),(0,0),"the returned input has a single owner after restart");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn queued_image_reference_repairs_existing_bytes_and_rejects_real_write_failure() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{"text":"one"},{"text":"two"},{"text":"three"}])).build().await;
        expose(&h);
        let image = json!({"type":"image","mime":"image/png","data":"AQIDBA=="});
        h.prompt("first", json!({"images":[image.clone()]})).await.unwrap();
        let path: String = eval(&h, "return S:info(nil).path").await;
        let attachment_dir = std::path::PathBuf::from(path.trim_end_matches(".jsonl").to_owned() + ".attachments");
        let name: String = eval(&h, "return mare.crypto.sha256(string.char(1,2,3,4))..'.png'").await;
        let object = attachment_dir.join(&name);
        std::fs::write(&object, b"partial previous crash").unwrap();
        let second = h.prompt("repair", json!({"images":[image.clone()]})).await.unwrap();
        assert!(second["error"].is_null(), "{second}");
        assert_eq!(
            std::fs::read(&object).unwrap(),
            [1, 2, 3, 4],
            "an existing partial object must be atomically repaired before reference commit"
        );
        h.follow_up_with("pending image", json!({"images":[image]})).await.unwrap();
        let backup = attachment_dir.with_extension("backup");
        std::fs::rename(&attachment_dir, &backup).unwrap();
        std::fs::write(&attachment_dir, b"not a directory").unwrap();
        let rejected = h.prompt("trigger failed consume", json!({})).await.unwrap();
        assert!(rejected["error"].is_string(), "{rejected}");
        let queued: i64 = eval(&h, "return #A:queued(nil).follow").await;
        assert_eq!(queued, 1, "failed reference preparation retains the accepted complete input");
        std::fs::remove_file(&attachment_dir).unwrap();
        std::fs::rename(&backup, &attachment_dir).unwrap();
        h.shutdown().await;
        let h = env.host().resume().build().await;
        expose(&h);
        let (count, data): (i64, String) = eval(&h, "local q=A:queued(nil).follow;return #q,q[1].images[1].data").await;
        assert_eq!((count, data), (1, "AQIDBA==".into()), "failed image consumption remains recoverable after restart");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn inbox_commit_from_a_tool_reuses_the_session_owned_writer() {
    local(async {
        let env=TestEnv::new().await;
        let h=env.host().build().await;
        expose(&h);
        let text:String=eval(&h,r#"
            assert(C:bail('agent/tool-state',{call_id='queue-from-tool',name='probe',state='started',durable=true})==true)
            mare.exec.run({tool='probe',call_id='queue-from-tool'},function()
                A:follow_up(nil,'accepted from protected tool context')
            end)
            return A:queued(nil).follow[1].text
        "#).await;
        assert_eq!(text,"accepted from protected tool context");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn steering_waiting_at_commit_cannot_cross_into_a_new_turn() {
    local(async {
        let env=TestEnv::new().await;
        let h=env.host().build().await;
        expose(&h);
        let (accepted,error,pending):(bool,String,i64)=eval(&h,r#"
            local first_tx,first_rx=mare.task.channel()
            local second_tx,second_rx=mare.task.channel()
            local release1,wait1=mare.task.channel()
            local release2,wait2=mare.task.channel()
            local requests=0
            C:on('request/ready',function()
                requests=requests+1
                if requests==1 then first_tx:send(true);wait1:recv()
                elseif requests==2 then second_tx:send(true);wait2:recv() end
            end)
            local queue_tx,queue_rx=mare.task.channel()
            local release_queue,wait_queue=mare.task.channel()
            C:on('session/commit-ready',function(batch)
                if #batch.inbox.steer>0 then queue_tx:send(true);wait_queue:recv() end
            end)
            local old=mare.task.spawn(function() A:prompt(nil,'old turn') end)
            first_rx:recv()
            local reply_tx,reply_rx=mare.task.channel()
            local steering=mare.task.spawn(function() reply_tx:send(table.pack(pcall(A.steer,A,nil,'old-turn-only input'))) end)
            queue_rx:recv()
            A:abort(nil,{keep_inbox=true})
            release1:send(true)
            old:wait()
            local fresh=mare.task.spawn(function() A:prompt(nil,'new turn') end)
            second_rx:recv()
            release_queue:send(true)
            local result=reply_rx:recv()
            steering:wait()
            local pending=#A:queued(nil).steer+#A:queued(nil).follow
            A:abort(nil,{keep_inbox=true})
            release2:send(true)
            fresh:wait()
            return result[1],tostring(result[2]),pending
        "#).await;
        assert!(!accepted,"stale steering must not be acknowledged for a replacement turn");
        assert!(error.contains("stale") || error.contains("changed"),"{error}");
        assert_eq!(pending,0,"old-turn steering cannot leak into the new turn inbox");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn malformed_attachment_marker_identity_is_rejected_before_queue_acceptance() {
    local(async {
        let env=TestEnv::new().await;
        let h=env.host().build().await;
        expose(&h);
        let rejected:i64=eval(&h,r#"
            local rejected=0
            for _,markers in ipairs({
                {{text='[Image #1]'}},
                {{text='[Image #1]',offset=-1}},
                {{text='[Image #99]',offset=0}},
                {},
            }) do
                local ok=pcall(A.follow_up,A,nil,'[Image #1]',{images={{type='image',mime='image/png',data='AQID'}},image_markers=markers})
                assert(not ok,'malformed marker identity must not be accepted')
                rejected=rejected+1
            end
            assert(#A:queued(nil).follow==0)
            assert(S:info(nil).path==nil,'rejected queue data must not create a session file')
            A:follow_up(nil,'empty image collection',{images={},image_markers={}})
            return rejected
        "#).await;
        assert_eq!(rejected,4);
        let reply=h.abort_with_inputs().await.unwrap();
        assert_eq!(reply["cancelled"][0]["text"],"empty image collection");
        assert_eq!(reply["cancelled"][0]["images"],json!([]),"known attachment arrays retain their array identity even when empty");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn abort_keep_inbox_during_consume_retains_queued_followup_across_restart() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([
                {"text": "first turn"},
                {"text": "should not run"}
            ]))
            .build()
            .await;
        expose(&h);
        let (delivered, follow_len, follow_text): (i64, usize, String) = eval(
            &h,
            r#"
            local at_commit_tx, at_commit_rx = mare.task.channel()
            local release_tx, release_rx = mare.task.channel()
            local started_tx, started_rx = mare.task.channel()
            local done_tx, done_rx = mare.task.channel()
            local delivered = 0
            C:on("agent/turn-start", function()
                delivered = delivered + 1
            end)
            C:on("session/commit-ready", function(ev)
                for _, m in ipairs(ev.messages or {}) do
                    if m._queue_id then
                        at_commit_tx:send(true)
                        release_rx:recv()
                        break
                    end
                end
            end)
            assert(A:follow_up(nil, "keep me"))
            local run_task = mare.task.spawn(function()
                done_tx:send(A:prompt(nil, "go"))
            end)
            assert(at_commit_rx:recv())
            local abort_task = mare.task.spawn(function()
                started_tx:send(true)
                assert(C.agent:abort({ keep_inbox = true }))
            end)
            assert(started_rx:recv())
            release_tx:send(true)
            abort_task:wait()
            run_task:wait()
            local res = done_rx:recv()
            assert(res.error == "aborted", tostring(res.error))
            local q = A:queued(nil)
            return delivered, #(q.follow or {}), q.follow and q.follow[1] and q.follow[1].text or ""
        "#,
        )
        .await;
        assert_eq!(delivered, 1);
        assert_eq!(follow_len, 1);
        assert_eq!(follow_text, "keep me");
        h.shutdown().await;

        let h2 = env.host().resume().build().await;
        expose(&h2);
        let (follow_len2, follow_text2): (usize, String) = eval(
            &h2,
            r#"
            local q = A:queued(nil)
            return #(q.follow or {}), q.follow and q.follow[1] and q.follow[1].text or ""
        "#,
        )
        .await;
        assert_eq!(follow_len2, 1);
        assert_eq!(follow_text2, "keep me");
        h2.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn abort_keep_inbox_during_turn_stopping_stops_before_next_turn() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([
                {"text": "first turn"},
                {"text": "should not run"}
            ]))
            .build()
            .await;
        expose(&h);
        let (turns, has_continue): (i64, bool) = eval(
            &h,
            r#"
            local stopping_tx, stopping_rx = mare.task.channel()
            local release_tx, release_rx = mare.task.channel()
            local started_tx, started_rx = mare.task.channel()
            local done_tx, done_rx = mare.task.channel()
            local turns = 0
            C:on("agent/turn-start", function()
                turns = turns + 1
            end)
            C:on("agent/turn-stopping", function()
                stopping_tx:send(true)
                release_rx:recv()
                return "continue"
            end)
            local run_task = mare.task.spawn(function()
                done_tx:send(A:prompt(nil, "go"))
            end)
            assert(stopping_rx:recv())
            local abort_task = mare.task.spawn(function()
                started_tx:send(true)
                assert(C.agent:abort({ keep_inbox = true }))
            end)
            assert(started_rx:recv())
            release_tx:send(true)
            abort_task:wait()
            run_task:wait()
            local res = done_rx:recv()
            assert(res.error == "aborted", tostring(res.error))
            local has_continue = false
            for _, m in ipairs(A:messages(nil)) do
                for _, block in ipairs(m.content or {}) do
                    if block.text == "continue" then
                        has_continue = true
                    end
                end
            end
            return turns, has_continue
        "#,
        )
        .await;
        assert_eq!(turns, 1);
        assert!(!has_continue);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn frontend_abort_turn_retains_queued_followup_across_restart() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([
                {"text": "first turn"},
                {"text": "should not run"}
            ]))
            .build()
            .await;
        expose(&h);
        let (delivered, follow_len, follow_text): (i64, usize, String) = eval(
            &h,
            r#"
            local at_commit_tx, at_commit_rx = mare.task.channel()
            local release_tx, release_rx = mare.task.channel()
            local started_tx, started_rx = mare.task.channel()
            local done_tx, done_rx = mare.task.channel()
            local delivered = 0
            C:on("agent/turn-start", function()
                delivered = delivered + 1
            end)
            C:on("session/commit-ready", function(ev)
                for _, m in ipairs(ev.messages or {}) do
                    if m._queue_id then
                        at_commit_tx:send(true)
                        release_rx:recv()
                        break
                    end
                end
            end)
            assert(A:follow_up(nil, "keep on pause"))
            local run_task = mare.task.spawn(function()
                done_tx:send(A:prompt(nil, "go"))
            end)
            assert(at_commit_rx:recv())
            local abort_task = mare.task.spawn(function()
                started_tx:send(true)
                assert(C:bail("frontend/abort-turn", {
                    turn_id = A:state(nil).turn_id,
                    cause = "user",
                    keep_inbox = true,
                }))
            end)
            assert(started_rx:recv())
            release_tx:send(true)
            abort_task:wait()
            run_task:wait()
            local res = done_rx:recv()
            assert(res.error == "aborted", tostring(res.error))
            local q = A:queued(nil)
            return delivered, #(q.follow or {}), q.follow and q.follow[1] and q.follow[1].text or ""
        "#,
        )
        .await;
        assert_eq!(delivered, 1);
        assert_eq!(follow_len, 1);
        assert_eq!(follow_text, "keep on pause");
        h.shutdown().await;

        let h2 = env.host().resume().build().await;
        expose(&h2);
        let (follow_len2, follow_text2): (usize, String) = eval(
            &h2,
            r#"
            local q = A:queued(nil)
            return #(q.follow or {}), q.follow and q.follow[1] and q.follow[1].text or ""
        "#,
        )
        .await;
        assert_eq!(follow_len2, 1);
        assert_eq!(follow_text2, "keep on pause");
        h2.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn queued_prompt_refused_by_readiness_preserves_queue_without_persisting() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{"text":"ok after ready"}])).build().await;
        expose(&h);
        let (not_sent, queued_len, history_len, sent_text): (bool, i64, i64, String) = eval(
            &h,
            r#"
            local refuse = true
            C:on('request/ready', function()
                if refuse then
                    return { decision = 'deny', reason = 'not ready yet' }
                end
            end)
            assert(A:follow_up(nil, 'queued before ready'))
            local queued_before = A:queued(nil).follow
            assert(#queued_before == 1)
            local id_before = queued_before[1].id

            local res = A:prompt(nil, '', { queued = true })
            assert(res.not_sent == true, 'refused queued prompt must return not_sent')
            local queued_after = A:queued(nil).follow
            assert(#queued_after == 1 and queued_after[1].id == id_before, 'queued item and its identity must stay in queue')
            local msgs_after = #A:messages(nil)
            assert(msgs_after == 0, 'refused queued prompt must not persist queued items to history')

            refuse = false
            local ok_res = A:prompt(nil, '', { queued = true })
            assert(not ok_res.not_sent and not ok_res.error, tostring(ok_res.error))
            return res.not_sent == true, #A:queued(nil).follow, msgs_after, ok_res.text
            "#,
        )
        .await;
        assert!(not_sent);
        assert_eq!(queued_len, 0, "accepted queued prompt consumes the queue");
        assert_eq!(history_len, 0, "refused queued prompt must not persist to history");
        assert_eq!(sent_text, "ok after ready");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn queued_prompt_refused_by_request_lease_preserves_queue_and_attachments() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{"text":"ok after lease"}])).build().await;
        expose(&h);
        let (not_sent, lease_err, queued_len, history_len, sent_text, image_count): (
            bool,
            String,
            i64,
            i64,
            String,
            i64,
        ) = eval(
            &h,
            r#"
            assert(A:follow_up(nil, 'queued [Image #1]', {
                images = { { type = 'image', mime = 'image/png', data = 'AQID' } },
                image_markers = { { text = '[Image #1]', offset = 7 } },
            }))
            local queued_before = A:queued(nil).follow
            assert(#queued_before == 1)
            local id_before = queued_before[1].id

            local held_lease = assert(mare.request_lease())
            local res = A:prompt(nil, '', { queued = true })
            assert(res.not_sent == true, 'lease-refused queued prompt must return not_sent')
            local queued_after = A:queued(nil).follow
            assert(#queued_after == 1 and queued_after[1].id == id_before, string.format('queued item and identity must stay in queue on lease failure: len=%d id=%s expected=%s err=%s', #queued_after, tostring(queued_after[1] and queued_after[1].id), tostring(id_before), tostring(res.error)))
            assert(#(queued_after[1].images or {}) == 1, 'queued image attachment must stay in queue on lease failure')
            local msgs_after = #A:messages(nil)
            assert(msgs_after == 0, 'lease-refused queued prompt must not persist queued items to history')

            held_lease:release()
            local ok_res = A:prompt(nil, '', { queued = true })
            assert(not ok_res.not_sent and not ok_res.error, tostring(ok_res.error))
            local img_n = 0
            for _, m in ipairs(A:messages(nil)) do
                if m.role == 'user' then
                    for _, b in ipairs(m.content or {}) do
                        if b.type == 'image' then img_n = img_n + 1 end
                    end
                end
            end
            return res.not_sent == true, tostring(res.error or ''), #A:queued(nil).follow, msgs_after, ok_res.text, img_n
            "#,
        )
        .await;
        assert!(not_sent);
        assert!(lease_err.contains("another request is in progress"), "{lease_err}");
        assert_eq!(queued_len, 0, "accepted queued prompt consumes the queue");
        assert_eq!(history_len, 0, "lease-refused queued prompt must not persist to history");
        assert_eq!(sent_text, "ok after lease");
        assert_eq!(image_count, 1, "preserved queued attachment must be sent after lease is released");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn concurrent_queue_observer_notifications_arrive_in_commit_order() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        let (seen, final_queued): (String, i64) = eval(
            &h,
            r#"
            local entered_tx, entered_rx = mare.task.channel()
            local release_tx, release_rx = mare.task.channel()
            local gate = true
            local order = {}
            C:on('agent/queue', function(ev)
                if gate and #(ev.follow or {}) == 1 then
                    gate = false
                    entered_tx:send(true)
                    release_rx:recv()
                end
            end, { priority = 1000 })
            C:on('agent/queue', function(ev)
                order[#order + 1] = tostring(#(ev.follow or {}))
            end, { priority = -1000 })

            local t1 = mare.task.spawn(function() assert(A:follow_up(nil, 'first')) end)
            entered_rx:recv()
            local t2 = mare.task.spawn(function() assert(A:follow_up(nil, 'second')) end)
            t2:wait()
            release_tx:send(true)
            t1:wait()
            return table.concat(order, ','), #A:queued(nil).follow
            "#,
        )
        .await;
        assert_eq!(seen, "1,2", "observers must receive queue snapshots in commit order");
        assert_eq!(final_queued, 2);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn media_support_checks_all_fields_across_nil_holes_and_video_flag() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        let (content_err, images_err, videos_err, audio_err, steer_err, follow_err, flagged_err): (
            String,
            String,
            String,
            String,
            String,
            String,
            String,
        ) = eval(
            &h,
            r#"
            -- `attachments` is nil here; content/images/videos must still be inspected (no ipairs nil-hole skip).
            local r_content = A:prompt(nil, 'watch', {
                content = { { type = 'video', url = 'https://example.com/clip.mp4' } },
            })
            local r_images = A:prompt(nil, 'watch', {
                images = { { kind = 'video', mime = 'video/mp4', data = 'AAAA' } },
            })
            local r_videos = A:prompt(nil, 'watch', {
                videos = { { path = 'clip.mp4' } },
            })
            local r_audio = A:prompt(nil, 'listen', {
                content = { { type = 'audio', mime = 'audio/pcm', data = 'AAAA' } },
            })
            local ok_steer, r_steer = pcall(A.steer, A, nil, 'watch', {
                content = { { type = 'video', url = 'https://example.com/clip.mp4' } },
            })
            assert(not ok_steer, 'steer with video must fail')
            local ok_follow, r_follow = pcall(A.follow_up, A, nil, 'watch', {
                images = { { mime = 'video/webm', data = 'AAAA' } },
            })
            assert(not ok_follow, 'follow_up with video must fail')

            -- Even when model.video == true, agent has no video transport and must reject explicitly.
            local llm = C:inject('llm')
            local orig_current = llm.current
            llm.current = function(self)
                local m = orig_current(self) or {}
                m.video = true
                return m
            end
            local r_flagged = A:prompt(nil, 'watch', {
                content = { { type = 'video', url = 'https://example.com/clip.mp4' } },
            })
            llm.current = orig_current

            return tostring(r_content.error),
                tostring(r_images.error),
                tostring(r_videos.error),
                tostring(r_audio.error),
                tostring(r_steer),
                tostring(r_follow),
                tostring(r_flagged.error)
            "#,
        )
        .await;
        assert!(content_err.contains("unsupported"), "content video must be rejected: {content_err}");
        assert!(images_err.contains("unsupported"), "images video must be rejected: {images_err}");
        assert!(videos_err.contains("unsupported"), "videos field must be rejected: {videos_err}");
        assert!(audio_err.contains("unsupported"), "content audio must be rejected: {audio_err}");
        assert!(steer_err.contains("unsupported"), "steer video must be rejected: {steer_err}");
        assert!(follow_err.contains("unsupported"), "follow_up video must be rejected: {follow_err}");
        assert!(
            flagged_err.contains("not implemented") || flagged_err.contains("unsupported"),
            "model.video=true without transport must still be rejected: {flagged_err}"
        );
        h.shutdown().await;
    })
    .await
}
