//! Session switching, reloads, turn/side-request/compaction cancellation and drain.

use super::*;

#[tokio::test]
async fn new_during_stream_keeps_the_aborted_turn_in_the_old_session() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "text": format!("OLD-STREAM-{}", "old ".repeat(1500)), "delay_ms": 10 },
            { "text": "NEW-REPLY" }
        ]);
        let h = env.host().builtins(&["compact", "usage"]).faux(script).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"STREAM_STARTED = false
            C.cordis:on("item/delta", function(e) if e.kind == "text" then STREAM_STARTED = true end end)"#,
        )
        .await;
        let old = h.clone();
        let run = tokio::task::spawn_local(async move { old.prompt("OLD-REQUEST", json!({})).await.unwrap() });
        wait_until(10, "old stream to start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return STREAM_STARTED").await }
        })
        .await;
        let (old_id, old_path): (String, String) = eval(&h, "return S:info().id, S:info().path").await;
        exec(&h, r#"CM:run("/new")"#).await;
        run.await.unwrap();
        global(&h, "OLD_ID", old_id.clone());
        wait_until(10, "new session after old turn ends", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return S:info().id ~= OLD_ID and not A:get().busy").await }
        })
        .await;
        let res = h.prompt("NEW-REQUEST", json!({})).await.unwrap();
        assert_eq!(res["text"], "NEW-REPLY", "{res}");
        let new_path: String = eval(&h, "return S:info().path").await;
        assert_ne!(old_path, new_path);
        h.shutdown().await;
        let old_log = std::fs::read_to_string(&old_path).unwrap();
        let new_log = std::fs::read_to_string(&new_path).unwrap();
        assert!(new_log.contains("NEW-REQUEST") && new_log.contains("NEW-REPLY"), "{new_log}");
        assert!(
            !new_log.contains("OLD-REQUEST") && !new_log.contains("OLD-STREAM") && !new_log.contains("turn_aborted"),
            "old turn leaked into new session: {new_log}"
        );
        assert!(old_log.contains("OLD-REQUEST") && old_log.contains("turn_aborted"), "{old_log}");
        let completed_old_runs = old_log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| entry["kind"] == "agent/run-end")
            .count();
        assert_eq!(completed_old_runs, 0, "a cancelled run cannot become a fork boundary: {old_log}");
    })
    .await
}

/// Every public session switch must refuse an active turn, not only the /new command.
#[tokio::test]
async fn direct_session_switches_refuse_a_running_turn_without_cross_session_writes() {
    local(async {
        for method in ["new", "load", "fork"] {
            let env = TestEnv::new().await;
            let h = env
                .host()
                .builtins(&["compact", "usage"])
                .faux(json!([{ "text": format!("OLD-{}", "slow ".repeat(500)), "delay_ms": 10 }]))
                .build()
                .await;
            expose(&h);
            exec(
                &h,
                r#"STREAM_STARTED = false
                C.cordis:on("item/delta", function(e) if e.kind == "text" then STREAM_STARTED = true end end)"#,
            )
            .await;
            let running = h.clone();
            let turn = tokio::task::spawn_local(async move { running.prompt("OLD-REQUEST", json!({})).await.unwrap() });
            wait_until(5, "the old stream to start", || {
                let h = h.clone();
                async move { eval::<bool>(&h, "return STREAM_STARTED").await }
            })
            .await;
            let (old_id, old_path): (String, String) = eval(&h, "return S:info().id, S:info().path").await;
            global(&h, "SWITCH", method);
            global(&h, "OLD_PATH", old_path.clone());
            let (ok, err, after): (bool, String, String) = eval(
                &h,
                r#"
                local ok, err = pcall(function()
                    if SWITCH == "new" then return S:create() end
                    if SWITCH == "load" then return S:load({ path = OLD_PATH }) end
                    return S:fork({ session_id = S:info().id })
                end)
                return ok, tostring(err), S:info().id"#,
            )
            .await;
            turn.await.unwrap();
            assert!(!ok && err.contains("turn"), "{method}: {err}");
            assert_eq!(after, old_id, "{method} switched the active session");
            h.shutdown().await;
            let log = std::fs::read_to_string(old_path).unwrap();
            assert!(log.contains("OLD-REQUEST") && log.contains("OLD-"), "{method}: {log}");
        }
    })
    .await
}

/// A turn is not settled until its turn/completed listeners finish, even if agent.busy is false.
#[tokio::test]
async fn session_switch_waits_for_agent_end_listeners_to_finish() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        exec(
            &h,
            r#"ENDING = false
            C.cordis:on("turn/completed", function() ENDING = true; mare.task.sleep(300) end)"#,
        )
        .await;
        let running = h.clone();
        let turn = tokio::task::spawn_local(async move { running.prompt("old turn", json!({})).await.unwrap() });
        wait_until(5, "the end listener to start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return ENDING").await }
        })
        .await;
        let (busy, switched, error): (bool, bool, String) = eval(
            &h,
            r#"
            local busy = A:get().busy
            local ok, err = pcall(S.create, S)
            return busy, ok, tostring(err)"#,
        )
        .await;
        turn.await.unwrap();
        assert!(!busy, "the regression requires the interval after busy becomes false");
        assert!(!switched && error.contains("turn"), "the previous turn is still ending: {error}");
        h.shutdown().await;
    })
    .await
}

/// Reloading the current session must not close its writer while a new turn can still start.
#[tokio::test]
async fn reloading_current_session_rejects_a_concurrent_turn_and_allows_retry() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([{ "text": "seed" }, { "text": "concurrent reply" }]))
            .build()
            .await;
        expose(&h);
        h.prompt("seed prompt", json!({})).await.unwrap();
        let path: String = eval(&h, "return S:info().path").await;
        exec(
            &h,
            r#"LOADING = false
            local original = mare.store.read_tail_snapshot
            mare.store.read_tail_snapshot = function(...)
                LOADING = true; mare.task.sleep(300); return original(...)
            end"#,
        )
        .await;
        global(&h, "LOAD_PATH", path.clone());
        let load_host = h.clone();
        let loading = tokio::task::spawn_local(async move {
            eval::<(bool, String)>(
                &load_host,
                r#"local ok, err = pcall(S.load, S, { path = LOAD_PATH }) return ok, tostring(err)"#,
            )
            .await
        });
        wait_until(5, "session reload to pause", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return LOADING").await }
        })
        .await;
        let err = h.prompt("concurrent prompt", json!({})).await.unwrap_err();
        let (loaded, reason) = loading.await.unwrap();
        assert!(loaded, "reload should finish after rejecting the concurrent turn: {reason}");
        assert!(err.to_string().contains("switch") && err.to_string().contains("retry"), "{err}");
        let retried = h.prompt("concurrent prompt", json!({})).await.unwrap();
        assert_eq!(retried["text"], "concurrent reply", "retry must retain the session writer: {retried}");
        h.shutdown().await;
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("concurrent prompt") && text.contains("concurrent reply"), "{text}");
    })
    .await
}

#[tokio::test]
async fn new_refuses_to_switch_if_the_aborted_turn_never_finishes() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([{ "text": "old reply" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        h.prompt("old request", json!({})).await.unwrap();
        let old_id: String = eval(&h, "return S:info().id").await;
        exec(
            &h,
            r#"
            BUSY, ABORTS = true, 0
            A.activity = function() return { busy = BUSY, queued = 0 } end
            A.cancel = function() ABORTS = ABORTS + 1; BUSY = false; return { removed = mare.json.array() } end
            CM:run("/new")
            CM:run("/new")"#,
        )
        .await;
        wait_until(5, "the cancellation timeout warning", || {
            let h = h.clone();
            async move { notices(&h).await.contains("previous turn did not stop in time") }
        })
        .await;
        let (id, aborts, warnings): (String, i64, String) =
            eval(&h, "return S:info().id, ABORTS, table.concat(N, '\\n')").await;
        assert_eq!(id, old_id, "a missing turn/completed must never switch sessions");
        assert_eq!(aborts, 1, "a repeated /new must not launch another cancellation");
        assert!(warnings.contains("already waiting") && warnings.contains("did not stop in time"), "{warnings}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn new_does_not_reset_a_different_session_while_waiting() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"
            BUSY = true
            A.activity = function() return { busy = BUSY, queued = 0 } end
            A.cancel = function() BUSY = false; return { removed = mare.json.array() } end
            CM:run("/new")
            S:create()
            CHANGED_ID = S:info().id
            C.cordis:get("bus"):emit("turn/completed", { turn_id = "t-1", status = "completed" })"#,
        )
        .await;
        wait_until(5, "the session-change warning", || {
            let h = h.clone();
            async move { notices(&h).await.contains("active session changed") }
        })
        .await;
        assert!(eval::<bool>(&h, "return S:info().id == CHANGED_ID").await);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn new_cancels_and_drains_a_running_side_request_before_switching() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([{ "text": "initial reply" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());
        h.prompt("old session", json!({})).await.unwrap();
        let (old_id, old_path): (String, String) = eval(&h, "return S:info().id, S:info().path").await;
        exec(&h, r#"
            SIDE_STARTED, SIDE_DONE, SIDE_CANCELLED = false, false, false
            L:register_provider({
                provider = "sideprobe", is_configured = function() return true end,
                models = { { model_id = "m", name = "Side Probe", context_window = 100000, max_output = 4096 } },
                stream = function(req)
                    SIDE_STARTED = true
                    mare.task.sleep(150)
                    SIDE_CANCELLED = req.cancel and req.cancel:is_cancelled() or false
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "side answer" } },
                        usage = { input = 50, output = 5, cache_read = 0, cache_write = 0 } }
                end,
            })
            mare.task.spawn(function()
                L:complete({ model = L:resolve("sideprobe/m"), purpose = "btw",
                    messages = { { role = "user", content = { { type = "text", text = "side question" } } } }, tools = {} })
                SIDE_DONE = true
            end)"#).await;
        wait_until(5, "side request starts", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return SIDE_STARTED").await }
        }).await;
        exec(&h, r#"CM:run("/new")"#).await;
        let id_during: String = eval(&h, "return S:info().id").await;
        assert_eq!(id_during, old_id, "the old session must remain until the side request is drained");
        global(&h, "OLD_ID", old_id);
        wait_until(5, "side request drains and session changes", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return SIDE_DONE and S:info().id ~= OLD_ID").await }
        }).await;
        let (cancelled, side): (bool, i64) = eval(&h, "return SIDE_CANCELLED, U:totals().side_requests").await;
        assert!(cancelled, "the old session's side request must receive cancellation");
        assert_eq!(side, 0, "late old-session usage must not enter new session totals");
        h.prompt("new session", json!({})).await.unwrap();
        let new_path: String = eval(&h, "return S:info().path").await;
        h.shutdown().await;
        let old_log = std::fs::read_to_string(old_path).unwrap();
        let new_log = std::fs::read_to_string(new_path).unwrap();
        assert!(old_log.contains("usage/side-v1") && old_log.contains("sideprobe"), "{old_log}");
        assert!(!new_log.contains("usage/side-v1") && !new_log.contains("sideprobe"), "{new_log}");
    }).await
}

#[tokio::test]
async fn direct_session_switches_drain_side_requests_before_closing_the_old_log() {
    local(async {
        for action in ["new", "load", "fork"] {
            let env = TestEnv::new().await;
            let target = env.write_session("target.jsonl", &[]);
            let h = env.host().builtins(&["compact", "usage"]).faux(json!([{ "text": "initial reply" }])).build().await;
            expose(&h);
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "U", h.service_table("usage").unwrap());
            global(&h, "TARGET", target.to_string_lossy().to_string());
            h.prompt("old session", json!({})).await.unwrap();
            let (old_id, old_path): (String, String) = eval(&h, "return S:info().id, S:info().path").await;
            exec(&h, r#"
                SIDE_STARTED, SIDE_DONE, SIDE_CANCELLED = false, false, false
                L:register_provider({
                    provider = "sideprobe", is_configured = function() return true end,
                    models = { { model_id = "m", name = "Side Probe", context_window = 100000, max_output = 4096 } },
                    stream = function(req)
                        SIDE_STARTED = true
                        mare.task.sleep(150)
                        SIDE_CANCELLED = req.cancel and req.cancel:is_cancelled() or false
                        return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "side" } },
                            usage = { input = 51, output = 5, cache_read = 0, cache_write = 0 } }
                    end,
                })
                mare.task.spawn(function()
                    L:complete({ model = L:resolve("sideprobe/m"), purpose = "btw",
                        messages = { { role = "user", content = { { type = "text", text = "side question" } } } }, tools = {} })
                    SIDE_DONE = true
                end)"#).await;
            wait_until(5, "side request starts", || {
                let h = h.clone();
                async move { eval::<bool>(&h, "return SIDE_STARTED").await }
            }).await;
            let command = match action {
                "new" => "S:create()",
                "load" => "S:load({ path = TARGET })",
                "fork" => "S:fork({ session_id = S:info().id })",
                _ => unreachable!(),
            };
            exec(&h, command).await;
            let (id, done, cancelled, side): (String, bool, bool, i64) =
                eval(&h, "return S:info().id, SIDE_DONE, SIDE_CANCELLED, U:totals().side_requests").await;
            assert_ne!(id, old_id, "{action}");
            assert!(done && cancelled, "{action}: side request must be cancelled and drained");
            assert_eq!(side, if action == "fork" { 1 } else { 0 }, "{action}");
            h.shutdown().await;
            let old_log = std::fs::read_to_string(old_path).unwrap();
            assert!(old_log.contains("usage/side-v1") && old_log.contains("sideprobe"), "{action}: {old_log}");
        }
    }).await
}

#[tokio::test]
async fn peer_session_create_can_cancel_in_process_compaction() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        let old_id: String = eval(&h, "return S:info().id").await;
        exec(
            &h,
            r#"
            BUSY_CALLS, CANCEL_CALLS, COMPACT_RUNNING = 0, 0, true
            K.busy = function()
                BUSY_CALLS = BUSY_CALLS + 1
                return COMPACT_RUNNING
            end
            K.cancel = function()
                CANCEL_CALLS = CANCEL_CALLS + 1
                COMPACT_RUNNING = false
            end
        "#,
        )
        .await;

        let caller = h.kernel.open_owner("compact-peer-test", "root").unwrap();
        h.kernel.set_caller_access(
            caller,
            Some(mare_kernel::CallerAccess {
                is_peer: true,
                allows: std::rc::Rc::new(|service, method, access| {
                    service == "session" && method == "create" && access == "peer"
                }),
            }),
        );
        let permitted = (
            h.kernel.permitted_for_caller(Some(caller), "compact", "busy"),
            h.kernel.permitted_for_caller(Some(caller), "compact", "cancel"),
        );
        assert_eq!(permitted, (true, true), "peer work must reach in-process compact methods");
        let result = h
            .kernel
            .call_service_export(caller, None, "session", "create", json!({}), Default::default())
            .await
            .expect("peer-granted session.create must drain compact through its in-process methods");
        assert_ne!(result["session_id"].as_str().unwrap(), old_id);
        let (busy_calls, cancel_calls, running): (i64, i64, bool) =
            eval(&h, "return BUSY_CALLS, CANCEL_CALLS, COMPACT_RUNNING").await;
        assert!(busy_calls > 0, "session switch must inspect compaction");
        assert_eq!(cancel_calls, 1, "session switch must cancel the running compaction");
        assert!(!running);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn new_cancels_running_compaction_before_switching() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "text": format!("first answer {}", "work ".repeat(1000)) },
            { "text": format!("second answer {}", "work ".repeat(1000)) },
            { "text": "slow summary ".repeat(1000), "delay_ms": 10 }
        ]);
        let cfg = json!({ "plugins": { "compact": { "auto": false, "keep_recent_tokens": 1, "stages": ["local"] } } });
        let h = env.host().builtins(&["compact", "usage"]).faux(script).config(cfg).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        h.prompt("first question", json!({})).await.unwrap();
        h.prompt("second question", json!({})).await.unwrap();
        let (old_id, old_path): (String, String) = eval(&h, "return S:info().id, S:info().path").await;
        global(&h, "OLD_ID", old_id.clone());
        exec(&h, r#"CM:run("/compact")"#).await;
        wait_until(5, "compaction side request", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return K:busy() and L:side_requests_pending(OLD_ID)").await }
        })
        .await;
        exec(&h, r#"CM:run("/new")"#).await;
        wait_until(5, "compaction stops before the session switch", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return not K:busy() and S:info().id ~= OLD_ID").await }
        })
        .await;
        let old_log = std::fs::read_to_string(old_path).unwrap();
        assert!(!old_log.contains("\"type\":\"compaction\""), "cancelled compaction must not commit: {old_log}");
        assert_eq!(eval::<i64>(&h, "return #A:list_messages().data").await, 0, "new session starts empty");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn queued_side_commands_do_not_start_in_a_replaced_session() {
    local(async {
        for command in ["/btw question", "/compact"] {
            let env = TestEnv::new().await;
            let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).build().await;
            expose(&h);
            fake_ui(&h).await;
            global(&h, "CM", h.service_table("commands").unwrap());
            global(&h, "K", h.service_table("compact").unwrap());
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "COMMAND", command.to_string());
            exec(
                &h,
                r#"
                CALLS = 0
                K.run = function() CALLS = CALLS + 1; return { status = "compacted", tokens_before = 0, tokens_after = 0 } end
                L.complete = function()
                    CALLS = CALLS + 1
                    return { stop_reason = "stop", content = { { type = "text", text = "answer" } } }
                end
                CM:run(COMMAND)
                CM:run("/new")"#,
            )
            .await;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert_eq!(eval::<i64>(&h, "return CALLS").await, 0, "{command} must not start in the new session");
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn new_refuses_to_switch_when_a_side_request_ignores_cancellation() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([{ "text": "initial reply" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());
        h.prompt("old session", json!({})).await.unwrap();
        let old_id: String = eval(&h, "return S:info().id").await;
        exec(&h, r#"
            SIDE_STARTED, SIDE_DONE = false, false
            L:register_provider({
                provider = "slow-side", is_configured = function() return true end,
                models = { { model_id = "m", name = "Slow Side", context_window = 100000, max_output = 4096 } },
                stream = function()
                    SIDE_STARTED = true
                    mare.task.sleep(1300)
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "side" } },
                        usage = { input = 51, output = 5, cache_read = 0, cache_write = 0 } }
                end,
            })
            mare.task.spawn(function()
                L:complete({ model = L:resolve("slow-side/m"), purpose = "btw",
                    messages = { { role = "user", content = { { type = "text", text = "side question" } } } }, tools = {} })
                SIDE_DONE = true
            end)"#).await;
        wait_until(5, "side request starts", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return SIDE_STARTED").await }
        }).await;
        exec(&h, r#"CM:run("/new")"#).await;
        wait_until(5, "side cancellation timeout", || {
            let h = h.clone();
            async move { notices(&h).await.contains("side requests did not stop in time") }
        }).await;
        assert_eq!(eval::<String>(&h, "return S:info().id").await, old_id);
        wait_until(5, "the late side result", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return SIDE_DONE").await }
        }).await;
        assert_eq!(eval::<i64>(&h, "return U:totals().side_requests").await, 1);
        assert_eq!(eval::<String>(&h, "return S:info().id").await, old_id);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn reloading_current_session_accepts_an_equivalent_path_spelling() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([{ "text": "answer" }])).build().await;
        expose(&h);
        h.prompt("question", json!({})).await.unwrap();
        let path: String = eval(&h, "return S:info().path").await;
        let path = std::path::Path::new(&path);
        let alias = format!("{}/./{}", path.parent().unwrap().display(), path.file_name().unwrap().to_string_lossy());
        global(&h, "ALIAS_PATH", alias);
        let (ok, error, count): (bool, String, i64) = eval(
            &h,
            r#"
            local ok, err = pcall(S.load, S, { path = ALIAS_PATH })
            return ok, tostring(err), #A:list_messages().data
        "#,
        )
        .await;
        assert!(ok, "equivalent path must reuse the current writer: {error}");
        assert_eq!(count, 2, "the loaded conversation remains intact");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cancelled_new_during_side_request_drain_releases_switch_lease() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([{ "text": "SEED" }, { "text": "NEXT" }]))
            .build()
            .await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        h.prompt("BEFORE", json!({})).await.unwrap();
        let (id, path): (String, String) = eval(&h, "return S:info().id, S:info().path").await;
        let (finished, switching, after): (bool, bool, String) = eval(
            &h,
            r#"
            local pending, cancel = L.side_requests_pending, L.cancel_side_requests
            L.side_requests_pending = function() return true end
            L.cancel_side_requests = function() end
            local finished = mare.task.timeout(40, function() S:create() end)
            L.side_requests_pending, L.cancel_side_requests = pending, cancel
            return finished, S:switching(), S:info().id
        "#,
        )
        .await;
        assert!(!finished && !switching);
        assert_eq!(after, id);
        assert_eq!(h.prompt("AFTER", json!({})).await.unwrap()["text"], "NEXT");
        h.shutdown().await;
        assert!(std::fs::read_to_string(path).unwrap().contains("AFTER"));
    })
    .await
}
