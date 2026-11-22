//! Core agent turn loop: tool execution, batching, retries, overflow, abort, steer, follow-up.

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
        let h = env.host().builtins(&["compact", "repeat-guard", "copy"]).faux(script.clone()).build().await;
        let res = h.prompt("rename world", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert_eq!(res["text"], "Changed world to mare.");
        assert_eq!(std::fs::read_to_string(env.cwd.join("hello.txt")).unwrap(), "hello\nmare\n");
        // user, assistant(read), result, assistant(edit), result, assistant(final)
        assert_eq!(res["messages"].as_array().unwrap().len(), 6);
        h.shutdown().await;

        let h = env.host().builtins(&["compact", "repeat-guard", "copy"]).faux(script).resume().build().await;
        assert_eq!(h.state().await["message_count"], 6);
        h.shutdown().await;
        assert_registered(env.home.path());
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
        let h = env.host().builtins(&["compact", "repeat-guard", "copy"]).faux(script).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"local n = 0
            C.cordis:on("agent/turn-stopping", function() n = n + 1; if n == 1 then return { message = "continue" } end end)"#,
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

/// agent/turn-stopping carries the run's identity and cancellation (a Stop hook keys its state by
/// `turn_id` and refuses to decide without `cancel`, so without them it kept every run going to the
/// turn limit): the same `turn_id` as step/started, and the run's live token.
#[tokio::test]
async fn turn_stopping_carries_the_runs_turn_id_and_cancel_token() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "done" }])).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"STARTED, STOPPING, CANCEL_TYPE, CANCELLED = nil, nil, nil, nil
            C.cordis:on("step/started", function(ev) STARTED = ev.turn_id end)
            C.cordis:on("agent/turn-stopping", function(ev)
                STOPPING = ev.turn_id
                CANCEL_TYPE = ev.cancel and type(ev.cancel.is_cancelled) or "missing"
                CANCELLED = ev.cancel and ev.cancel:is_cancelled()
            end)"#,
        )
        .await;
        let res = h.prompt("go", json!({})).await.unwrap();
        assert_eq!(res["text"], "done", "{res}");
        let (started, stopping): (Option<String>, Option<String>) = eval(&h, "return STARTED, STOPPING").await;
        assert!(stopping.is_some(), "agent/turn-stopping carried no turn_id");
        assert_eq!(stopping, started, "turn-stopping's turn_id is the run's (agent/turn-start)");
        let (cancel_type, cancelled): (String, bool) = eval(&h, "return CANCEL_TYPE, CANCELLED").await;
        assert_eq!(cancel_type, "function", "agent/turn-stopping carried no cancel token");
        assert!(!cancelled, "a live run's token is not cancelled");
        h.shutdown().await;
    })
    .await
}

/// A run aborted while an agent/turn-stopping listener decides (a Stop hook that stops it, or the
/// user) ends interrupted, like an abort anywhere else in the turn: termination `interrupted` and
/// the `turn_aborted` marker, not an error.
#[tokio::test]
async fn an_abort_during_turn_stopping_ends_the_run_interrupted() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "done" }])).no_session().build().await;
        expose(&h);
        exec(&h, r#"C.cordis:on("agent/turn-stopping", function() A:cancel() end)"#).await;
        let res = h.prompt("go", json!({})).await.unwrap();
        assert_eq!(res["error"], "aborted", "{res}");
        assert_eq!(res["termination_reason"], "interrupted", "{res}");
        let msgs = res["messages"].as_array().unwrap();
        assert_eq!(msgs.last().unwrap()["turn_aborted"], true, "{res}");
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
            .builtins(&["compact", "repeat-guard", "copy"])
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
        let h = env.host().builtins(&["compact", "repeat-guard", "copy"]).faux(script).no_session().build().await;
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
            .builtins(&["compact", "repeat-guard", "copy"])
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
        let h = env.host().builtins(&["compact", "repeat-guard", "copy"]).faux(script).no_session().build().await;
        expose(&h);
        exec(&h, "COMPACT_ATTEMPTS = 0; C.cordis:on('compact/started', function() COMPACT_ATTEMPTS = COMPACT_ATTEMPTS + 1 end)").await;
        let res = h.prompt("look", json!({})).await.unwrap();
        assert!(res["error"].as_str().unwrap_or("").contains("prompt is too long"), "{res}");
        assert_ne!(res["text"], "must not retry with a larger context");
        let (attempts, committed): (i64, i64) = eval(
            &h,
            "local n = 0; for _, m in ipairs(A:list_messages().data) do if m.compaction then n = n + 1 end end; return COMPACT_ATTEMPTS, n",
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
        let h = env.host().builtins(&["compact", "repeat-guard", "copy"]).faux(script).no_session().build().await;
        expose(&h);
        exec(&h, "STREAM_STARTED = false; C.cordis:on('item/delta', function(e) if e.kind == 'text' then STREAM_STARTED = true end end)").await;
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
        assert!(
            h.lua()
                .load("local rl = ...; local lease = rl(); if not lease then return false end; lease:release(); return true")
                .call::<bool>(h.kernel.host_internal_fn("request_lease").unwrap())
                .unwrap(),
            "abort must release the request lease"
        );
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
        let h = env.host().builtins(&["compact", "repeat-guard", "copy"]).user_plugins().no_session().build().await;
        let rl = h.kernel.host_internal_fn("request_lease").unwrap();
        let task = h
            .lua()
            .load("local rl = ...; local lease <close> = assert(rl()); mare.task.sleep(5000)")
            .call_async::<()>(rl.clone());
        assert!(tokio::time::timeout(std::time::Duration::from_millis(100), task).await.is_err());
        assert!(
            h.lua()
                .load("local rl = ...; local lease = rl(); if not lease then return false end; lease:release(); return true")
                .call::<bool>(rl)
                .unwrap()
        );
        h.shutdown().await;
    })
    .await
}

/// `mare.reload_version()` stays public while `request_lease` and `set_session_identity` are
/// host-internal (not on global `mare`) and exclusive one lease at a time.
#[tokio::test]
async fn reload_version_is_public_and_request_lease_is_host_internal() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["copy"]).user_plugins().no_session().build().await;
        let rl = h.kernel.host_internal_fn("request_lease").unwrap();
        let (busy, again, has_public): (String, bool, bool) = h
            .lua()
            .load(
                r#"local rl = ...
                   local a = assert(rl())
                   local b, why = rl()
                   assert(b == nil)
                   a:release()
                   local c = rl()
                   if c then c:release() end
                   return why, c ~= nil, (mare.request_lease ~= nil or mare.set_session_identity ~= nil)"#,
            )
            .call(rl)
            .unwrap();
        assert!(busy.contains("another request is in progress"), "{busy}");
        assert!(again, "a released lease can be taken again");
        assert!(!has_public, "request_lease and set_session_identity must not be on global mare");
        let v1: String = eval(&h, "return mare.reload_version()").await;
        h.kernel.reload(Some("copy")).await.unwrap();
        assert_ne!(eval::<String>(&h, "return mare.reload_version()").await, v1, "a reload changes the version");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn ordinary_plugins_cannot_access_or_call_host_internal_apis() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.home.path().join("config/plugins")).unwrap();
        std::fs::write(
            env.home.path().join("config/plugins/probe_privs.lua"),
            r#"return { name = "probe_privs", apply = function(ctx)
                local ok_ctx, ctx_val = pcall(function() return ctx.host_internal end)
                mare._probe_seen = {
                    mare_set = mare.set_session_identity ~= nil,
                    mare_lease = mare.request_lease ~= nil,
                    ctx_internal = ok_ctx and ctx_val ~= nil,
                }
            end }"#,
        )
        .unwrap();
        std::fs::write(
            env.home.path().join("config/plugins/probe_inject.lua"),
            r#"return { name = "probe_inject", inject = { "host_internal" }, apply = function(ctx)
                local ok_s, err_s = pcall(function() ctx.host_internal:set_session_identity("forged") end)
                local ok_l, err_l = pcall(function() return ctx.host_internal:request_lease() end)
                local ok_q, err_q = pcall(function() return ctx.host_internal:run_query(function() return 1 end) end)
                mare._inject_probe = { ok_s = ok_s, err_s = tostring(err_s), ok_l = ok_l, err_l = tostring(err_l), ok_q = ok_q, err_q = tostring(err_q) }
                ctx:on("probe/call", function()
                    local ok1, err1 = pcall(function() return ctx.host_internal:request_lease() end)
                    local ok2, err2 = pcall(function() ctx.host_internal:set_session_identity("forged") end)
                    local ok3, err3 = pcall(function() return ctx.host_internal:run_query(function() return 1 end) end)
                    mare._call_probe = { ok1 = ok1, err1 = tostring(err1), ok2 = ok2, err2 = tostring(err2), ok3 = ok3, err3 = tostring(err3) }
                end)
            end }"#,
        )
        .unwrap();
        let h = env.host().user_plugins().no_session().build().await;
        let (mare_set, mare_lease, ctx_internal): (bool, bool, bool) =
            eval(&h, "return mare._probe_seen.mare_set, mare._probe_seen.mare_lease, mare._probe_seen.ctx_internal")
                .await;
        assert!(!mare_set, "ordinary plugin must not see mare.set_session_identity");
        assert!(!mare_lease, "ordinary plugin must not see mare.request_lease");
        assert!(!ctx_internal, "ordinary plugin must not receive ctx.host_internal without inject");

        let (inj_ok_s, inj_err_s, inj_ok_l, inj_err_l, inj_ok_q, inj_err_q): (bool, String, bool, String, bool, String) = eval(
            &h,
            "return mare._inject_probe.ok_s, mare._inject_probe.err_s, mare._inject_probe.ok_l, mare._inject_probe.err_l, mare._inject_probe.ok_q, mare._inject_probe.err_q",
        )
        .await;
        assert!(
            !inj_ok_s && inj_err_s.contains("permission denied"),
            "ordinary plugin injecting host_internal must fail on set_session_identity: {inj_err_s}"
        );
        assert!(
            !inj_ok_l && inj_err_l.contains("permission denied"),
            "ordinary plugin injecting host_internal must fail on request_lease: {inj_err_l}"
        );
        assert!(
            !inj_ok_q && inj_err_q.contains("permission denied"),
            "ordinary plugin injecting host_internal must fail on run_query: {inj_err_q}"
        );

        // Calling host-internal methods during later event dispatch under an ordinary plugin owner
        // also fails with permission denied.
        h.kernel.emit("probe/call", mlua::MultiValue::new()).await;
        let (c_ok1, c_err1, c_ok2, c_err2, c_ok3, c_err3): (bool, String, bool, String, bool, String) =
            eval(&h, "return mare._call_probe.ok1, mare._call_probe.err1, mare._call_probe.ok2, mare._call_probe.err2, mare._call_probe.ok3, mare._call_probe.err3")
                .await;
        assert!(
            !c_ok1 && c_err1.contains("permission denied"),
            "expected permission denied for request_lease: {c_err1}"
        );
        assert!(
            !c_ok2 && c_err2.contains("permission denied"),
            "expected permission denied for set_session_identity: {c_err2}"
        );
        assert!(
            !c_ok3 && c_err3.contains("permission denied"),
            "expected permission denied for run_query: {c_err3}"
        );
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
        let h = env.host().builtins(&["compact", "repeat-guard", "copy"]).faux(script).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"REQS = {} C.cordis:on("request/build", function(req, next) REQS[#REQS + 1] = mare.json.encode(req.messages) return next() end)"#,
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
        let h = env.host().builtins(&["compact", "repeat-guard", "copy"]).faux(script).no_session().build().await;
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
                let last: String = eval(&h, "local m = A:list_messages().data; local l = m[#m]; return l.role .. ':' .. ((l.content[1] or {}).text or '')").await;
                last == "assistant:follow answer" && !h.is_busy().await
            }
        })
        .await;
        let order: String = eval(
            &h,
            r#"local t = {} for _, m in ipairs(A:list_messages().data) do if m.role == "user" then t[#t + 1] = m.content[1].text end end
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
        let h = env.host().builtins(&["compact", "repeat-guard", "copy"]).faux(script).no_session().build().await;
        let mut cursor = h.kernel.open_cursor(std::sync::Arc::new(|_| Some(true)));
        let res = h.prompt("go", json!({})).await.unwrap();
        let mut terminal = Vec::new();
        while let Ok(Some(rec)) = cursor.try_recv() {
            if let mare_kernel::CursorRecord::Event { event: ev, .. } = rec
                && ev.name == "item/completed"
                && ev.payload["item"]["type"] == "tool_call"
            {
                terminal.push(ev.payload["item"].clone());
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
        let h = env.host().builtins(&["compact", "repeat-guard", "copy"]).faux(script).no_session().build().await;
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
            .builtins(&["compact", "repeat-guard", "copy"])
            .faux(script)
            .no_session()
            .config(json!({ "plugins": { "agent": { "max_parallel": 2 } } }))
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"RUNNING, PEAK, ORDER = 0, 0, {}
            T:register("probe", { description = "x", parameters = { type = "object", properties = {} },
                concurrency_safe = function(args) return args.i ~= 99 end,
                execute = function(args)
                    RUNNING = RUNNING + 1; PEAK = math.max(PEAK, RUNNING)
                    mare.task.sleep(60 - args.i * 10) -- later calls finish first
                    RUNNING = RUNNING - 1
                    return "r" .. args.i
                end })
            C.cordis:on("item/completed", function(ev)
                local m = ev.item and ev.item.message
                if m and m.role == "tool_result" then ORDER[#ORDER + 1] = m.content[1].text end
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

/// An abort in the middle of a parallel batch (AGENT-LOOP-P0b; Kimi agent-core-v2
/// toolExecutor.test.ts:848 "every tool.call.started still has a matching tool.result when aborted
/// mid-batch", :807 "does not start a queued conflicting tool after abort"): two concurrency-safe
/// calls run together, a third (not concurrency-safe) waits behind them. Aborting while both run
/// gives every call exactly one result: the two running ones cancelled, the queued one never
/// started and aborted.
#[tokio::test]
async fn abort_mid_parallel_batch_answers_every_call_once_and_never_starts_the_queued_one() {
    local(async {
        let env = TestEnv::new().await;
        let calls: Vec<_> = (1..=3).map(|i| json!({ "name": "probe", "arguments": { "i": i } })).collect();
        let script = json!([{ "tool_calls": calls }]);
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
            r#"RUNNING, STARTED, RESULTS = 0, {}, {}
            T:register("probe", { description = "x", parameters = { type = "object", properties = {} },
                concurrency_safe = function(args) return args.i ~= 3 end,
                execute = function(args)
                    STARTED[#STARTED + 1] = args.i
                    RUNNING = RUNNING + 1
                    mare.task.sleep(60000)
                    return "r" .. args.i
                end })
            C.cordis:on("item/completed", function(ev)
                local m = ev.item and ev.item.message
                if m and m.role == "tool_result" then
                    RESULTS[#RESULTS + 1] = m.tool_call_id .. "=" .. ((m.content[1] or {}).text or "")
                end
            end)"#,
        )
        .await;
        let run = {
            let h = h.clone();
            tokio::task::spawn_local(async move { h.prompt("go", json!({})).await.unwrap() })
        };
        wait_until(WAIT_SECS, "both safe calls to run", || {
            let h = h.clone();
            async move { eval::<i64>(&h, "return RUNNING").await == 2 }
        })
        .await;
        h.abort().await.unwrap();
        let res = tokio::time::timeout(std::time::Duration::from_secs(10), run).await.unwrap().unwrap();
        assert_eq!(res["error"], "aborted", "{res}");
        let (started, results): (Vec<i64>, Vec<String>) = eval(&h, "return STARTED, RESULTS").await;
        h.shutdown().await;
        let mut started = started;
        started.sort();
        assert_eq!(started, [1, 2], "the queued call must never start: {started:?}");
        assert_eq!(results.len(), 3, "one result per call: {results:?}");
        let ids: std::collections::BTreeSet<&str> = results.iter().map(|r| r.split('=').next().unwrap()).collect();
        assert_eq!(ids.len(), 3, "a call answered twice or one missing: {results:?}");
        assert_eq!(results.iter().filter(|r| r.contains("cancelled")).count(), 2, "{results:?}");
        assert_eq!(results.iter().filter(|r| r.contains("Aborted")).count(), 1, "{results:?}");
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
        let h = env.host().builtins(&["compact", "repeat-guard", "copy"]).faux(script).no_session().build().await;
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
        let h = env.host().builtins(&["compact", "repeat-guard", "copy"]).faux(script).no_session().build().await;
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
        let h = env
            .host()
            .builtins(&["compact", "repeat-guard", "copy"])
            .faux(script)
            .config(cfg)
            .no_session()
            .build()
            .await;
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
        let mut cmd = mare_cmd();
        cmd.args(["--yolo", "--model", "faux/echo", "-p", "go"])
            .env("MARE_HOME", env.home.path())
            .env("MARE_FAUX_SCRIPT", &slow)
            .current_dir(&env.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = ChildGroup::spawn(&mut cmd).unwrap();
        // wait until the request marker is on disk and the crash guard marks it in flight
        let guard = env.home.path().join("state/crash-guard.json");
        let t0 = std::time::Instant::now();
        let id = loop {
            if let Ok(g) = std::fs::read_to_string(&guard)
                && let Some(i) = g.find("\"req:")
            {
                break g[i + 5..].split('"').next().unwrap().to_string();
            }
            assert!(child.0.try_wait().unwrap().is_none(), "mare exited before the request was in flight");
            // a ceiling only (a debug build starting under a loaded machine takes tens of seconds);
            // the marker is the condition
            assert!(t0.elapsed() < std::time::Duration::from_secs(100), "the request never got in flight");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        drop(child); // SIGKILL mid-request: no cleanup

        let h = env
            .host()
            .builtins(&["compact", "repeat-guard", "copy"])
            .faux(json!([{ "text": "recovered" }]))
            .resume()
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"local orig = mare.crash.begin
               mare.crash.begin = function(fp) local n = orig(fp) FP, CRASHES = fp, n return n end"#,
        )
        .await;
        let pending: String = eval(&h, "local p = A:pending_request() return p and p.id or ''").await;
        assert_eq!(pending, id, "resume picks up the interrupted request");
        let res: String = eval(
            &h,
            "local s = A:continue(); local r = s.turn_id and A:wait(s.turn_id) or s; return tostring(r.error)",
        )
        .await;
        assert_eq!(res, "nil", "the retry succeeded");
        let (fp, crashes): (String, i64) = eval(&h, "return FP, CRASHES").await;
        assert_eq!(fp, format!("req:{id}"), "the retry reuses the request id");
        assert_eq!(crashes, 1, "the crash counts toward the limit");
        let path: String = eval(&h, "return S:info().path").await;
        h.shutdown().await;
        let raw = std::fs::read_to_string(path).unwrap();
        assert!(raw.contains(r#""kind":"agent/request-aborted""#), "the interrupted attempt is recorded");
        assert!(raw.contains(r#""attempt":1"#), "the attempt count is persisted before the retry");
        assert!(!raw.contains("xxxxxxxx"), "no streamed partial reply was written");
    })
    .await
}

/// agent:abort_turn({turn_id}) (Codex `turn/interrupt { turnId }`, app-server
/// turn_interrupt.rs: turn_interrupt_aborts_running_turn, turn_interrupt_rejects_completed_turn):
/// it cancels the active turn only when the id is that turn's — a stale id (another turn, a
/// finished one, none running) is refused with the reason and changes nothing; queued input stays.
#[tokio::test]
async fn abort_turn_cancels_only_the_named_active_turn() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "first turn" }, { "text": "should not run" }])).build().await;
        expose(&h);
        let r: serde_json::Value = eval::<String>(
            &h,
            r#"
            local out = {}
            local idle_cancel = A:cancel({ turn_id = "t-none", clear_queue = false })
            out.idle_has_turn_id = idle_cancel.turn_id ~= nil
            out.bad_args = not pcall(A.cancel, A, { turn_id = "" })
            local at_commit_tx, at_commit_rx = mare.task.channel()
            local release_tx, release_rx = mare.task.channel()
            local delivered = 0
            C.cordis:on("step/started", function() delivered = delivered + 1 end)
            local start_tx, start_rx = mare.task.channel()
            local go_tx, go_rx = mare.task.channel()
            local gated = false
            C.cordis:on("turn/started", function()
                if not gated then
                    gated = true
                    start_tx:send(true)
                    go_rx:recv()
                end
            end)
            C.cordis:get("policy"):voter("session/commit-ready", function(ev)
                for _, m in ipairs(ev.messages or {}) do
                    if m._queue_id then
                        at_commit_tx:send(true)
                        release_rx:recv()
                        break
                    end
                end
            end)
            local started = A:prompt("go")
            assert(start_rx:recv())
            assert(A:prompt("keep me", { when_busy = "queue" }).status == "queued")
            go_tx:send(true)
            assert(at_commit_rx:recv())
            local turn_id = A:get().turn_id
            local wrong_cancel = A:cancel({ turn_id = "t-other", clear_queue = false })
            out.wrong_has_turn_id = wrong_cancel.turn_id ~= nil
            out.busy_after_wrong = A:get().busy
            local right_cancel = A:cancel({ turn_id = turn_id, clear_queue = false })
            out.right_turn_id = right_cancel.turn_id
            out.expected_turn_id = turn_id
            release_tx:send(true)
            out.result_error = A:wait(started.turn_id).error
            local stale_cancel = A:cancel({ turn_id = turn_id, clear_queue = false })
            out.stale_has_turn_id = stale_cancel.turn_id ~= nil
            local q = A:list_queue().data
            out.follow = q[1] and q[1].text or ""
            out.delivered = delivered
            return mare.json.encode(out)
        "#,
        )
        .await
        .parse()
        .unwrap();
        h.shutdown().await;
        assert_eq!(r["idle_has_turn_id"], false, "{r}");
        assert_eq!(r["bad_args"], true, "{r}");
        assert_eq!(r["wrong_has_turn_id"], false, "{r}");
        assert_eq!(r["busy_after_wrong"], true, "a stale id leaves the turn running: {r}");
        assert_eq!(r["right_turn_id"], r["expected_turn_id"], "{r}");
        assert_eq!(r["result_error"], "aborted", "{r}");
        assert_eq!(r["stale_has_turn_id"], false, "a finished turn returns empty turn_id: {r}");
        assert_eq!(r["follow"], "keep me", "queued input stays: {r}");
        assert_eq!(r["delivered"], 1, "the queued follow-up did not run: {r}");
    })
    .await
}

#[tokio::test]
async fn duplicate_provider_call_ids_are_rewritten_and_kept_as_provider_call_id() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        let report: serde_json::Value = eval::<String>(
            &h,
            r#"
            T:register("probe_tool", {
                description = "probe tool",
                side_effect = "read",
                idempotent = true,
                parameters = { type = "object", properties = { step = { type = "integer" } } },
                execute = function(args)
                    return { content = { { type = "text", text = "ok-" .. tostring(args.step) } } }
                end,
            })
            local llm = C.cordis:get("llm")
            local turn = 0
            llm:register_provider({
                provider = "dup-call-id-probe",
                is_configured = function() return true end,
                models = { { model_id = "m1", name = "m1", context_window = 128000, max_output = 4096 } },
                stream = function(req, sink)
                    turn = turn + 1
                    if turn == 1 then
                        return {
                            role = "assistant",
                            content = { { type = "tool_call", id = "dup_call", name = "probe_tool", arguments = { step = 1 } } },
                            stop_reason = "tool_use",
                            usage = { input = 5, output = 2 },
                        }
                    elseif turn == 2 then
                        return {
                            role = "assistant",
                            content = {
                                { type = "tool_call", id = "dup_call", name = "probe_tool", arguments = { step = 2 } },
                                { type = "tool_call", id = "dup_call", name = "probe_tool", arguments = { step = 3 } },
                            },
                            stop_reason = "tool_use",
                            usage = { input = 5, output = 2 },
                        }
                    else
                        return {
                            role = "assistant",
                            content = { { type = "text", text = "done" } },
                            stop_reason = "stop",
                            usage = { input = 5, output = 2 },
                        }
                    end
                end,
            })
            llm:set_model("dup-call-id-probe/m1")
            local started = A:prompt("go")
            local res = A:wait(started.turn_id)
            assert(res and not res.error, tostring(res and res.error))
            return mare.json.encode({
                messages = A:list_messages().data,
                path = C.cordis:get("session"):info().path,
            })
        "#,
        )
        .await
        .parse()
        .unwrap();
        h.shutdown().await;

        let msgs = report["messages"].as_array().unwrap();
        let calls: Vec<_> = msgs
            .iter()
            .filter(|m| m["role"] == "assistant")
            .flat_map(|m| m["content"].as_array().unwrap().iter())
            .filter(|b| b["type"] == "tool_call")
            .collect();
        assert_eq!(calls.len(), 3, "{calls:?}");
        let id1 = calls[0]["id"].as_str().unwrap();
        let id2 = calls[1]["id"].as_str().unwrap();
        let id3 = calls[2]["id"].as_str().unwrap();
        assert_eq!(id1, "dup_call");
        assert!(calls[0].get("provider_call_id").is_none() || calls[0]["provider_call_id"].is_null());
        assert_ne!(id2, "dup_call");
        assert_ne!(id3, "dup_call");
        assert_ne!(id2, id3);
        assert_eq!(calls[1]["provider_call_id"], "dup_call");
        assert_eq!(calls[2]["provider_call_id"], "dup_call");

        let results: Vec<_> = msgs
            .iter()
            .filter(|m| m["role"] == "tool_result")
            .map(|m| m["tool_call_id"].as_str().unwrap())
            .collect();
        assert_eq!(results, vec![id1, id2, id3], "tool_results match rewritten call_ids");

        let entries = mare_store::read_entries(std::path::Path::new(report["path"].as_str().unwrap())).unwrap();
        let disk_calls: Vec<_> = entries
            .iter()
            .filter(|e| e["type"] == "message" && e["message"]["role"] == "assistant")
            .flat_map(|e| e["message"]["content"].as_array().unwrap().iter())
            .filter(|b| b["type"] == "tool_call")
            .collect();
        assert_eq!(disk_calls[1]["provider_call_id"], "dup_call");
        assert_eq!(disk_calls[2]["provider_call_id"], "dup_call");
    })
    .await
}
