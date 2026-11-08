//! Agent loop with the scripted faux model: tool execution, batching, turn-stopping, retries,
//! abort, steer, follow-up and tool errors (pi agent-session-*, Codex abort_tasks/pending_input).

use crate::common::*;
use serde_json::json;

#[tokio::test]
async fn tool_call_edits_file_and_session_resumes_with_same_context() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("hello.txt"), "hello\nworld\n").unwrap();
        let world = mare_edit::hashline::line_hash("world");
        let script = json!([
            { "text": "Reading.", "tool_calls": [{ "name": "read", "arguments": { "path": "hello.txt" } }] },
            { "tool_calls": [{ "name": "edit", "arguments": { "path": "hello.txt",
                "edits": [{ "op": "replace", "start": format!("2:{world}"), "lines": ["mare"] }] } }] },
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
            { "text": "looking", "tool_calls": [{ "name": "ls", "arguments": {} }] },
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
async fn abort_mid_stream_ends_the_turn() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([{ "text": "x".repeat(4000), "delay_ms": 10 }, { "text": "next" }]);
        let h = env.host().faux(script).no_session().build().await;
        let h2 = h.clone();
        let run = tokio::task::spawn_local(async move { h2.prompt("long answer please", json!({})).await.unwrap() });
        wait_until(5, "turn to start", || {
            let h = h.clone();
            async move { h.is_busy().await }
        })
        .await;
        h.abort().await.unwrap();
        let res =
            tokio::time::timeout(std::time::Duration::from_secs(5), run).await.expect("abort was ignored").unwrap();
        assert_eq!(res["error"], "aborted", "{res}");
        assert!(!h.is_busy().await);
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
async fn steer_while_busy_reaches_the_next_request() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "text": "y".repeat(400), "delay_ms": 10, "tool_calls": [{ "name": "ls", "arguments": {} }] },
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
        wait_until(5, "turn to start", || {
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
        let script = json!([{ "text": "z".repeat(400), "delay_ms": 5 }, { "text": "follow answer" }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        let h2 = h.clone();
        let run = tokio::task::spawn_local(async move { h2.prompt("first", json!({})).await.unwrap() });
        wait_until(5, "turn to start", || {
            let h = h.clone();
            async move { h.is_busy().await }
        })
        .await;
        h.follow_up("and then this").await.unwrap();
        run.await.unwrap();
        wait_until(5, "follow-up turn", || {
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
        let res = h.prompt("go", json!({})).await.unwrap();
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
