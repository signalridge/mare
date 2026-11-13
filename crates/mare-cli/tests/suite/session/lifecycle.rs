//! Session lifecycle: delete, archive, rename, snapshots and commands that move the session.

use super::*;

#[tokio::test]
async fn new_during_stream_keeps_the_aborted_turn_in_the_old_session() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "text": format!("OLD-STREAM-{}", "old ".repeat(1500)), "delay_ms": 10 },
            { "text": "NEW-REPLY" }
        ]);
        let h = env.host().faux(script).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"STREAM_STARTED = false
            C:on("agent/stream", function(e) if e.type == "text_delta" then STREAM_STARTED = true end end)"#,
        )
        .await;
        let old = h.clone();
        let run = tokio::task::spawn_local(async move { old.prompt("OLD-REQUEST", json!({})).await.unwrap() });
        wait_until(10, "old stream to start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return STREAM_STARTED").await }
        })
        .await;
        let (old_id, old_path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
        exec(&h, r#"CM:run(nil, "/new")"#).await;
        run.await.unwrap();
        global(&h, "OLD_ID", old_id.clone());
        wait_until(10, "new session after old turn ends", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return S:info(nil).id ~= OLD_ID and not A:busy(nil)").await }
        })
        .await;
        let res = h.prompt("NEW-REQUEST", json!({})).await.unwrap();
        assert_eq!(res["text"], "NEW-REPLY", "{res}");
        let new_path: String = eval(&h, "return S:info(nil).path").await;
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
                .faux(json!([{ "text": format!("OLD-{}", "slow ".repeat(500)), "delay_ms": 10 }]))
                .build()
                .await;
            expose(&h);
            exec(
                &h,
                r#"STREAM_STARTED = false
                C:on("agent/stream", function(e) if e.type == "text_delta" then STREAM_STARTED = true end end)"#,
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
                    if SWITCH == "new" then return S:new() end
                    if SWITCH == "load" then return S:load(OLD_PATH) end
                    return S:fork(nil, true)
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

/// A turn is not settled until its agent/end listeners finish, even if agent.busy is false.
#[tokio::test]
async fn session_switch_waits_for_agent_end_listeners_to_finish() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "done" }])).build().await;
        expose(&h);
        exec(
            &h,
            r#"ENDING = false
            C:on("agent/end", function() ENDING = true; mare.task.sleep(300) end)"#,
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
            local busy = A:busy()
            local ok, err = pcall(S.new, S)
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
        let h = env.host().faux(json!([{ "text": "seed" }, { "text": "concurrent reply" }])).build().await;
        expose(&h);
        h.prompt("seed prompt", json!({})).await.unwrap();
        let path: String = eval(&h, "return S:info().path").await;
        exec(
            &h,
            r#"LOADING = false
            local original = mare.store._read_tail_snapshot
            mare.store._read_tail_snapshot = function(...)
                LOADING = true; mare.task.sleep(300); return original(...)
            end"#,
        )
        .await;
        global(&h, "LOAD_PATH", path.clone());
        let load_host = h.clone();
        let loading = tokio::task::spawn_local(async move {
            eval::<(bool, String)>(
                &load_host,
                r#"local ok, err = pcall(S.load, S, nil, LOAD_PATH) return ok, tostring(err)"#,
            )
            .await
        });
        wait_until(5, "session reload to pause", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return LOADING").await }
        })
        .await;
        let result = h.prompt("concurrent prompt", json!({})).await.unwrap();
        let (loaded, reason) = loading.await.unwrap();
        assert!(loaded, "reload should finish after rejecting the concurrent turn: {reason}");
        assert!(result["error"].as_str().is_some_and(|e| e.contains("switch") && e.contains("retry")), "{result}");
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
        let h = env.host().faux(json!([{ "text": "old reply" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        h.prompt("old request", json!({})).await.unwrap();
        let old_id: String = eval(&h, "return S:info(nil).id").await;
        exec(
            &h,
            r#"
            BUSY, ABORTS = true, 0
            A.busy = function() return BUSY end
            A.abort = function() ABORTS = ABORTS + 1; BUSY = false end
            CM:run(nil, "/new")
            CM:run(nil, "/new")"#,
        )
        .await;
        wait_until(5, "the cancellation timeout warning", || {
            let h = h.clone();
            async move { notices(&h).await.contains("previous turn did not stop in time") }
        })
        .await;
        let (id, aborts, warnings): (String, i64, String) =
            eval(&h, "return S:info(nil).id, ABORTS, table.concat(N, '\\n')").await;
        assert_eq!(id, old_id, "a missing agent/end must never switch sessions");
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
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"
            BUSY = true
            A.busy = function() return BUSY end
            A.abort = function() BUSY = false end
            CM:run(nil, "/new")
            S:new(nil)
            CHANGED_ID = S:info(nil).id
            C:emit("agent/end", {})"#,
        )
        .await;
        wait_until(5, "the session-change warning", || {
            let h = h.clone();
            async move { notices(&h).await.contains("active session changed") }
        })
        .await;
        assert!(eval::<bool>(&h, "return S:info(nil).id == CHANGED_ID").await);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn new_cancels_and_drains_a_running_side_request_before_switching() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "initial reply" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());
        h.prompt("old session", json!({})).await.unwrap();
        let (old_id, old_path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
        exec(&h, r#"
            SIDE_STARTED, SIDE_DONE, SIDE_CANCELLED = false, false, false
            L:register_provider(C, {
                name = "sideprobe", is_configured = function() return true end,
                models = { { id = "m", name = "Side Probe", context_window = 100000, max_output = 4096 } },
                stream = function(req)
                    SIDE_STARTED = true
                    mare.task.sleep(150)
                    SIDE_CANCELLED = req.cancel and req.cancel:is_cancelled() or false
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "side answer" } },
                        usage = { input = 50, output = 5, cache_read = 0, cache_write = 0 } }
                end,
            })
            C:spawn(function()
                L:complete(nil, { model = L:resolve(nil, "sideprobe/m"), purpose = "btw",
                    messages = { { role = "user", content = { { type = "text", text = "side question" } } } }, tools = {} })
                SIDE_DONE = true
            end)"#).await;
        wait_until(5, "side request starts", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return SIDE_STARTED").await }
        }).await;
        exec(&h, r#"CM:run(nil, "/new")"#).await;
        let id_during: String = eval(&h, "return S:info(nil).id").await;
        assert_eq!(id_during, old_id, "the old session must remain until the side request is drained");
        global(&h, "OLD_ID", old_id);
        wait_until(5, "side request drains and session changes", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return SIDE_DONE and S:info(nil).id ~= OLD_ID").await }
        }).await;
        let (cancelled, side): (bool, i64) = eval(&h, "return SIDE_CANCELLED, U:totals(nil).side_requests").await;
        assert!(cancelled, "the old session's side request must receive cancellation");
        assert_eq!(side, 0, "late old-session usage must not enter new session totals");
        h.prompt("new session", json!({})).await.unwrap();
        let new_path: String = eval(&h, "return S:info(nil).path").await;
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
            let h = env.host().faux(json!([{ "text": "initial reply" }])).build().await;
            expose(&h);
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "U", h.service_table("usage").unwrap());
            global(&h, "TARGET", target.to_string_lossy().to_string());
            h.prompt("old session", json!({})).await.unwrap();
            let (old_id, old_path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
            exec(&h, r#"
                SIDE_STARTED, SIDE_DONE, SIDE_CANCELLED = false, false, false
                L:register_provider(C, {
                    name = "sideprobe", is_configured = function() return true end,
                    models = { { id = "m", name = "Side Probe", context_window = 100000, max_output = 4096 } },
                    stream = function(req)
                        SIDE_STARTED = true
                        mare.task.sleep(150)
                        SIDE_CANCELLED = req.cancel and req.cancel:is_cancelled() or false
                        return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "side" } },
                            usage = { input = 51, output = 5, cache_read = 0, cache_write = 0 } }
                    end,
                })
                C:spawn(function()
                    L:complete(nil, { model = L:resolve(nil, "sideprobe/m"), purpose = "btw",
                        messages = { { role = "user", content = { { type = "text", text = "side question" } } } }, tools = {} })
                    SIDE_DONE = true
                end)"#).await;
            wait_until(5, "side request starts", || {
                let h = h.clone();
                async move { eval::<bool>(&h, "return SIDE_STARTED").await }
            }).await;
            let command = match action {
                "new" => "S:new(nil)",
                "load" => "S:load(nil, TARGET)",
                "fork" => "S:fork(nil, nil, true)",
                _ => unreachable!(),
            };
            exec(&h, command).await;
            let (id, done, cancelled, side): (String, bool, bool, i64) =
                eval(&h, "return S:info(nil).id, SIDE_DONE, SIDE_CANCELLED, U:totals(nil).side_requests").await;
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
async fn new_cancels_running_compaction_before_switching() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "text": format!("first answer {}", "work ".repeat(1000)) },
            { "text": format!("second answer {}", "work ".repeat(1000)) },
            { "text": "slow summary ".repeat(1000), "delay_ms": 10 }
        ]);
        let cfg = json!({ "plugins": { "compact": { "auto": false, "keep_recent_tokens": 1, "stages": ["local"] } } });
        let h = env.host().faux(script).config(cfg).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        h.prompt("first question", json!({})).await.unwrap();
        h.prompt("second question", json!({})).await.unwrap();
        let (old_id, old_path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
        global(&h, "OLD_ID", old_id.clone());
        exec(&h, r#"CM:run(nil, "/compact")"#).await;
        wait_until(5, "compaction side request", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return K:busy(nil) and L:side_requests_pending(nil, OLD_ID)").await }
        })
        .await;
        exec(&h, r#"CM:run(nil, "/new")"#).await;
        wait_until(5, "compaction stops before the session switch", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return not K:busy(nil) and S:info(nil).id ~= OLD_ID").await }
        })
        .await;
        let old_log = std::fs::read_to_string(old_path).unwrap();
        assert!(!old_log.contains("\"type\":\"compaction\""), "cancelled compaction must not commit: {old_log}");
        assert_eq!(eval::<i64>(&h, "return #A:messages(nil)").await, 0, "new session starts empty");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn queued_side_commands_do_not_start_in_a_replaced_session() {
    local(async {
        for command in ["/btw question", "/compact"] {
            let env = TestEnv::new().await;
            let h = env.host().faux(json!([])).build().await;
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
                K.run = function() CALLS = CALLS + 1; return true end
                L.complete = function()
                    CALLS = CALLS + 1
                    return { stop_reason = "stop", content = { { type = "text", text = "answer" } } }
                end
                CM:run(nil, COMMAND)
                CM:run(nil, "/new")"#,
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
        let h = env.host().faux(json!([{ "text": "initial reply" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());
        h.prompt("old session", json!({})).await.unwrap();
        let old_id: String = eval(&h, "return S:info(nil).id").await;
        exec(&h, r#"
            SIDE_STARTED, SIDE_DONE = false, false
            L:register_provider(C, {
                name = "slow-side", is_configured = function() return true end,
                models = { { id = "m", name = "Slow Side", context_window = 100000, max_output = 4096 } },
                stream = function()
                    SIDE_STARTED = true
                    mare.task.sleep(1300)
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "side" } },
                        usage = { input = 51, output = 5, cache_read = 0, cache_write = 0 } }
                end,
            })
            C:spawn(function()
                L:complete(nil, { model = L:resolve(nil, "slow-side/m"), purpose = "btw",
                    messages = { { role = "user", content = { { type = "text", text = "side question" } } } }, tools = {} })
                SIDE_DONE = true
            end)"#).await;
        wait_until(5, "side request starts", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return SIDE_STARTED").await }
        }).await;
        exec(&h, r#"CM:run(nil, "/new")"#).await;
        wait_until(5, "side cancellation timeout", || {
            let h = h.clone();
            async move { notices(&h).await.contains("side requests did not stop in time") }
        }).await;
        assert_eq!(eval::<String>(&h, "return S:info(nil).id").await, old_id);
        wait_until(5, "the late side result", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return SIDE_DONE").await }
        }).await;
        assert_eq!(eval::<i64>(&h, "return U:totals(nil).side_requests").await, 1);
        assert_eq!(eval::<String>(&h, "return S:info(nil).id").await, old_id);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn reloading_current_session_accepts_an_equivalent_path_spelling() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "answer" }])).build().await;
        expose(&h);
        h.prompt("question", json!({})).await.unwrap();
        let path: String = eval(&h, "return S:info(nil).path").await;
        let path = std::path::Path::new(&path);
        let alias = format!("{}/./{}", path.parent().unwrap().display(), path.file_name().unwrap().to_string_lossy());
        global(&h, "ALIAS_PATH", alias);
        let (ok, error, count): (bool, String, i64) = eval(
            &h,
            r#"
            local ok, err = pcall(S.load, S, nil, ALIAS_PATH)
            return ok, tostring(err), #A:messages(nil)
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
            format!("{{\"type\":\"session\",\"version\":2,\"id\":\"c\",\"parent_session\":\"{id}\"}}\n"),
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
        wait_until(WAIT_SECS, "the refusal", || {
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
        wait_until(WAIT_SECS, "the delete", || {
            let p = path.clone();
            async move { !std::path::Path::new(&p).exists() }
        })
        .await;
        wait_until(WAIT_SECS, "the row removed", || {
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
        wait_until(WAIT_SECS, "the archived row", || {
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
        wait_until(WAIT_SECS, "the unarchive", || {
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
            wait_until(WAIT_SECS, "the refusal", || {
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

/// SE bug 1: while a turn runs, nothing may move the session position — the turn would write
/// its messages under the moved leaf.
#[tokio::test]
async fn commands_that_move_the_session_refuse_while_a_turn_runs() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([{ "text": "one" }, { "text": "x".repeat(40_000), "delay_ms": 10 }]);
        let h = env.host().faux(script).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        h.prompt("first", json!({})).await.unwrap();
        let h2 = h.clone();
        let run = tokio::task::spawn_local(async move { h2.prompt("long one", json!({})).await });
        wait_until(WAIT_SECS, "the turn", || {
            let h = h.clone();
            async move { h.is_busy().await }
        })
        .await;
        let leaf: String = eval(&h, "return S:leaf(nil)").await;
        for cmd in ["/tree", "/fork", "/clone", "/label here", "/resume", "/undo", "/retry"] {
            exec(&h, "N = {}").await;
            exec(&h, &format!(r#"CM:run(nil, "{cmd}")"#)).await;
            let h3 = h.clone();
            wait_until(WAIT_SECS, cmd, move || {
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

#[tokio::test]
async fn cancelled_fork_during_attachment_preparation_keeps_old_session() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "SEED" }, { "text": "NEXT" }])).build().await;
        expose(&h);
        let img = json!([{ "type": "image", "mime": "image/png", "data": "UE5HLUNPTlRFTlQ=" }]);
        h.prompt("IMAGE", json!({"images":img})).await.unwrap();
        let (id, path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
        let dir = std::path::Path::new(&path).parent().unwrap();
        let count = || {
            std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
                .count()
        };
        let before = count();
        let (finished, entered, switching, after): (bool, bool, bool, String) = eval(
            &h,
            r#"
            WRITE_WAITING = false
            local reserve = mare.store._reserve_staging_attachments
            mare.store._reserve_staging_attachments = function(...)
                local stage = reserve(...)
                return { _write = function(_, ...) WRITE_WAITING = true; mare.task.sleep(500); return stage:_write(...) end,
                         close = function() return stage:close() end }
            end
            local finished = mare.task.timeout(40, function() S:fork(nil, nil, true) end)
            mare.store._reserve_staging_attachments = reserve
            return finished, WRITE_WAITING, S:switching(nil), S:info(nil).id
        "#,
        )
        .await;
        assert!(!finished && entered && !switching, "finished={finished}, entered={entered}, switching={switching}");
        assert_eq!(after, id);
        assert_eq!(count(), before, "no fork JSONL is created before attachment preparation finishes");
        assert!(std::fs::read_dir(dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains(".u1-")), "cancelled staging directory remains");
        assert_eq!(h.prompt("FOLLOW", json!({})).await.unwrap()["text"], "NEXT");
        h.shutdown().await;
        assert!(std::fs::read_to_string(path).unwrap().contains("FOLLOW"));
    })
    .await
}

#[tokio::test]
async fn disposed_session_cannot_publish_a_previously_prepared_load() {
    local(async {
        let env = TestEnv::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = dunce::canonicalize(elsewhere.path()).unwrap();
        let target = env.write_session("dispose-target.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let body = std::fs::read_to_string(&target).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&target, &body).unwrap();
        let h = env.host().build().await;
        expose(&h);
        global(&h, "TARGET", target.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            SELECT_WAITING = false
            mare.ui.connected = function() return true end
            mare.ui.select = function() SELECT_WAITING = true; mare.task.sleep(350); return 1 end
        "#,
        )
        .await;
        let loader = h.clone();
        let loading = tokio::task::spawn_local(async move {
            eval::<(bool, String)>(&loader, "local ok, e = pcall(S.load, S, nil, TARGET); return ok, tostring(e)").await
        });
        wait_until(5, "cwd selection", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return SELECT_WAITING").await }
        })
        .await;
        h.kernel.reload(Some("session")).await.unwrap();
        let new_session = h.service_table("session").unwrap();
        global(&h, "NEW_S", new_session);
        let (new_id, new_agent): (String, String) =
            eval(&h, "return NEW_S:info(nil).id, A:state(nil).session_id").await;
        let (ok, err) = loading.await.unwrap();
        assert!(!ok && err.contains("disposed"), "{err}");
        let (after_id, after_agent): (String, String) =
            eval(&h, "return NEW_S:info(nil).id, A:state(nil).session_id").await;
        assert_eq!((after_id, after_agent), (new_id, new_agent));
        assert_eq!(std::fs::read_to_string(target).unwrap(), body);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn deferred_notification_wakes_after_session_provider_is_replaced() {
    local(async {
        let env = TestEnv::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = dunce::canonicalize(elsewhere.path()).unwrap();
        let target = env.write_session("wake-dispose.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let body = std::fs::read_to_string(&target).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&target, &body).unwrap();
        let h = env.host().faux(json!([{ "text": "WAKE-AFTER-RELOAD" }])).build().await;
        expose(&h);
        global(&h, "TARGET", target.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            SELECT_WAITING = false
            SELECT_TX, SELECT_RX = mare.task.channel()
            mare.ui.connected = function() return true end
            mare.ui.select = function() SELECT_WAITING = true; SELECT_RX:recv(); return 1 end
        "#,
        )
        .await;
        let loader = h.clone();
        let loading = tokio::task::spawn_local(async move {
            eval::<bool>(&loader, "local ok = pcall(S.load, S, nil, TARGET); return ok").await
        });
        wait_until(5, "cwd selection", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return SELECT_WAITING").await }
        })
        .await;
        exec(&h, "A:notify(nil, 'WAKE-ON-RELOAD', {wake=true})").await;
        assert!(!eval::<bool>(&h, "return A:busy(nil)").await);
        h.kernel.reload(Some("session")).await.unwrap();
        wait_until(5, "wake on replacement", || { let h = h.clone(); async move {
            eval::<String>(&h, "return mare.json.encode(A:messages(nil))").await.contains("WAKE-AFTER-RELOAD")
        }}).await;
        exec(&h, "SELECT_TX:send(true)").await;
        assert!(!loading.await.unwrap());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cancelled_new_during_side_request_drain_releases_switch_lease() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "SEED" }, { "text": "NEXT" }])).build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        h.prompt("BEFORE", json!({})).await.unwrap();
        let (id, path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
        let (finished, switching, after): (bool, bool, String) = eval(
            &h,
            r#"
            local pending, cancel = L.side_requests_pending, L.cancel_side_requests
            L.side_requests_pending = function() return true end
            L.cancel_side_requests = function() end
            local finished = mare.task.timeout(40, function() S:new(nil) end)
            L.side_requests_pending, L.cancel_side_requests = pending, cancel
            return finished, S:switching(nil), S:info(nil).id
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

#[tokio::test]
async fn cancelled_fork_during_full_history_read_preserves_loaded_session() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "partial-source.jsonl",
            &[
                msg("m1", None, "user", "FIRST"),
                msg("m2", Some("m1"), "assistant", "SECOND"),
                json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
                msg("m3", Some("c1"), "user", "LATEST"),
            ],
        );
        let h = env
            .host()
            .faux(json!([{ "text": "AFTER" }]))
            .config(json!({"plugins":{"usage":{"enabled":false}}}))
            .build()
            .await;
        expose(&h);
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(&h, "S:load(nil, TARGET)").await;
        let (id, old_messages): (String, String) =
            eval(&h, "return S:info(nil).id, mare.json.encode(A:messages(nil))").await;
        let (finished, entered, switching): (bool, bool, bool) = eval(
            &h,
            r#"
            READ_WAITING = false
            local read = mare.store._read_snapshot
            mare.store._read_snapshot = function(...) READ_WAITING = true; mare.task.sleep(500); return read(...) end
            local finished = mare.task.timeout(40, function() S:fork(nil, nil, true) end)
            mare.store._read_snapshot = read
            return finished, READ_WAITING, S:switching(nil)
        "#,
        )
        .await;
        assert!(!finished && entered && !switching, "finished={finished}, entered={entered}, switching={switching}");
        let (after_id, messages): (String, String) =
            eval(&h, "return S:info(nil).id, mare.json.encode(A:messages(nil))").await;
        assert_eq!((after_id, messages), (id, old_messages));
        assert_eq!(h.prompt("NEXT", json!({})).await.unwrap()["text"], "AFTER");
        h.shutdown().await;
        assert!(std::fs::read_to_string(path).unwrap().contains("NEXT"));
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn partial_fork_rejects_replaced_source_or_lock_during_read() {
    local(async {
        for (replace_lock, stage) in [
            (false, "before"),
            (true, "before"),
            (false, "during"),
            (true, "during"),
            (false, "after"),
            (true, "after"),
        ] {
            let env = TestEnv::new().await;
            let path = env.write_session(
                "partial-source-race.jsonl",
                &[
                    msg("m1", None, "user", "ORIGINAL"),
                    msg("m2", Some("m1"), "assistant", "ANSWER"),
                    json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
                    msg("m3", Some("c1"), "user", "LATEST"),
                ],
            );
            let replacement = std::fs::read_to_string(&path).unwrap().replace("ORIGINAL", "REPLACED");
            let h = env.host().config(json!({"plugins":{"usage":{"enabled":false}}})).build().await;
            expose(&h);
            global(&h, "TARGET", path.to_string_lossy().to_string());
            exec(&h, "S:load(nil, TARGET)").await;
            let (id, messages): (String, String) =
                eval(&h, "return S:info(nil).id, mare.json.encode(A:messages(nil))").await;
            let victim = if replace_lock { mare_store::lock_path(&path) } else { path.clone() };
            if stage == "before" {
                std::fs::rename(&victim, victim.with_extension("moved")).unwrap();
                if replace_lock {
                    std::fs::write(&victim, b"lock replacement").unwrap();
                } else {
                    std::fs::write(&victim, &replacement).unwrap();
                }
            }
            global(&h, "READ_STAGE", stage);
            exec(
                &h,
                r#"
                READ_WAITING = false
                local read = mare.store._read_snapshot
                mare.store._read_snapshot = function(...)
                    if READ_STAGE == 'after' then
                        local result = table.pack(read(...))
                        READ_WAITING = true; mare.task.sleep(200)
                        return table.unpack(result, 1, result.n)
                    end
                    READ_WAITING = true; mare.task.sleep(200); return read(...)
                end
            "#,
            )
            .await;
            let worker = h.clone();
            let forking = tokio::task::spawn_local(async move {
                eval::<(bool, String)>(
                    &worker,
                    "local ok, e = pcall(S.fork, S, nil, nil, true); return ok, tostring(e)",
                )
                .await
            });
            if stage != "before" {
                wait_until(5, "partial source read", || {
                    let h = h.clone();
                    async move { eval::<bool>(&h, "return READ_WAITING").await }
                })
                .await;
                std::fs::rename(&victim, victim.with_extension("moved")).unwrap();
                if replace_lock {
                    std::fs::write(&victim, b"lock replacement").unwrap();
                } else {
                    std::fs::write(&victim, &replacement).unwrap();
                }
            }
            let (ok, error) = forking.await.unwrap();
            assert!(!ok && error.contains("changed"), "lock={replace_lock}, stage={stage}: {error}");
            let (after_id, after_messages): (String, String) =
                eval(&h, "return S:info(nil).id, mare.json.encode(A:messages(nil))").await;
            assert_eq!((after_id, after_messages), (id, messages));
            h.shutdown().await;
        }
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn partial_fork_rechecks_source_at_publication() {
    local(async {
        for replace_lock in [false, true] {
            let env = TestEnv::new().await;
            let path = env.write_session(
                "partial-publish-race.jsonl",
                &[
                    msg("m1", None, "user", "ORIGINAL"),
                    msg("m2", Some("m1"), "assistant", "ANSWER"),
                    json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
                    msg("m3", Some("c1"), "user", "LATEST"),
                ],
            );
            let replacement = env.cwd.join("replacement-file");
            std::fs::write(&replacement, b"replacement").unwrap();
            let h = env.host().config(json!({"plugins":{"usage":{"enabled":false}}})).build().await;
            expose(&h);
            global(&h, "TARGET", path.to_string_lossy().to_string());
            global(
                &h,
                "VICTIM",
                if replace_lock { mare_store::lock_path(&path) } else { path.clone() }.to_string_lossy().to_string(),
            );
            global(&h, "REPLACEMENT", replacement.to_string_lossy().to_string());
            exec(&h, "S:load(nil, TARGET)").await;
            let (id, messages): (String, String) =
                eval(&h, "return S:info(nil).id, mare.json.encode(A:messages(nil))").await;
            let (ok, error): (bool, String) = eval(
                &h,
                r#"
                local check = A.check_session_revision
                local changed = false
                A.check_session_revision = function(...)
                    if not changed then
                        changed = true
                        mare.fs.rename(VICTIM, VICTIM .. '.moved')
                        mare.fs.rename(REPLACEMENT, VICTIM)
                    end
                    return check(...)
                end
                local ok, err = pcall(S.fork, S, nil, nil, true)
                A.check_session_revision = check
                return ok, tostring(err)
            "#,
            )
            .await;
            assert!(!ok && error.contains("changed"), "lock={replace_lock}: {error}");
            let (after_id, after_messages): (String, String) =
                eval(&h, "return S:info(nil).id, mare.json.encode(A:messages(nil))").await;
            assert_eq!((after_id, after_messages), (id, messages));
            assert!(!eval::<bool>(&h, "return S:switching(nil)").await, "pre-publication refusal is retryable");
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn expanding_partial_history_cannot_overwrite_a_new_session() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "expand-race.jsonl",
            &[
                msg("m1", None, "user", "ORIGINAL"),
                msg("m2", Some("m1"), "assistant", "ANSWER"),
                json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
                msg("m3", Some("c1"), "user", "LATEST"),
            ],
        );
        let h = env.host().config(json!({"plugins":{"usage":{"enabled":false}}})).build().await;
        expose(&h);
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            S:load(nil, TARGET)
            WAITING = false
            local read = mare.store._read_snapshot
            mare.store._read_snapshot = function(...)
                local result = table.pack(read(...))
                WAITING = true
                mare.task.sleep(200)
                return table.unpack(result, 1, result.n)
            end
        "#,
        )
        .await;
        let worker = h.clone();
        let expanding = tokio::task::spawn_local(async move {
            eval::<(bool, String)>(&worker, "local ok, e = pcall(S.entries, S, nil); return ok, tostring(e)").await
        });
        wait_until(5, "partial history read", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return WAITING").await }
        })
        .await;
        let (switched, new_id): (bool, String) =
            eval(&h, "local ok = pcall(S.new, S, nil); return ok, S:info(nil).id").await;
        let (expanded, _) = expanding.await.unwrap();
        let after: String = eval(&h, "return S:info(nil).id").await;
        assert!(!switched || !expanded || after == new_id, "history expansion overwrote the new session");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn partial_fork_refuses_source_modified_after_held_read() {
    local(async {
        use std::io::Write;
        let env = TestEnv::new().await;
        let path = env.write_session(
            "fork-revision-race.jsonl",
            &[
                msg("m1", None, "user", "ORIGINAL"),
                msg("m2", Some("m1"), "assistant", "ANSWER"),
                json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
                msg("m3", Some("c1"), "user", "LATEST"),
            ],
        );
        let h = env.host().config(json!({"plugins":{"usage":{"enabled":false}}})).build().await;
        expose(&h);
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            S:load(nil, TARGET)
            WAITING = false
            local read = mare.store._read_snapshot
            mare.store._read_snapshot = function(...)
                local result = table.pack(read(...))
                WAITING = true; mare.task.sleep(200)
                return table.unpack(result, 1, result.n)
            end
        "#,
        )
        .await;
        let id: String = eval(&h, "return S:info(nil).id").await;
        let worker = h.clone();
        let forking = tokio::task::spawn_local(async move {
            eval::<(bool, String)>(&worker, "local ok, e = pcall(S.fork, S, nil, nil, true); return ok, tostring(e)")
                .await
        });
        wait_until(5, "fork source read", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return WAITING").await }
        })
        .await;
        let mut external = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(external, "{{\"type\":\"name\",\"name\":\"external\"}}").unwrap();
        let (ok, error) = forking.await.unwrap();
        assert!(!ok && error.contains("changed"), "{error}");
        assert_eq!(eval::<String>(&h, "return S:info(nil).id").await, id);
        h.shutdown().await;
    })
    .await
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn partial_fork_retires_source_and_contains_retirement_failures() {
    local(async {
        for mode in ["success", "append", "close", "both"] {
            let env = TestEnv::new().await;
            let path = env.write_session(
                "fork-retire.jsonl",
                &[
                    msg("m1", None, "user", "ORIGINAL"),
                    msg("m2", Some("m1"), "assistant", "ANSWER"),
                    json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
                    msg("m3", Some("c1"), "user", "LATEST"),
                ],
            );
            let h = env
                .host()
                .faux(json!([{ "text": "FORK ANSWER" }]))
                .config(json!({"plugins":{"usage":{"enabled":false}}}))
                .build()
                .await;
            expose(&h);
            global(&h, "TARGET", path.to_string_lossy().to_string());
            exec(&h, "S:load(nil, TARGET)").await;
            let append = mode == "append";
            let close = mode == "close" || mode == "both";
            let fail_discard = mode == "both";
            let fail = h
                .lua()
                .create_function(move |lua, ()| {
                    mare_binding::exec_gate::fail_session_journal_ops(lua, 0, append, close);
                    if fail_discard {
                        mare_binding::exec_gate::fail_next_discard_before_release(lua);
                    }
                    Ok(())
                })
                .unwrap();
            global(&h, "FAIL_RETIRE", fail);
            let (ok, err, switching, fork_path, barrier): (bool, String, bool, String, String) = eval(
                &h,
                r#"
                local check = A.check_session_revision
                A.check_session_revision = function(...) FAIL_RETIRE(); return check(...) end
                local ok, err = pcall(S.fork, S, nil, nil, true)
                A.check_session_revision = check
                return ok, tostring(err), S:switching(nil), S:info(nil).path or '', tostring(mare.task._session_poison_reason())
            "#,
            )
            .await;
            if mode == "success" {
                assert!(ok && !switching, "{err}");
                assert!(std::fs::read_to_string(&path).unwrap().contains("\"state\":\"closed\""));
                assert_eq!(h.prompt("FORK CONTINUES", json!({})).await.unwrap()["text"], "FORK ANSWER");
                assert!(std::fs::read_to_string(fork_path).unwrap().contains("FORK CONTINUES"));
            } else {
                assert!(!ok && switching && err.contains("old session close failed"), "{mode}: {err}");
                assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
                if fail_discard {
                    assert!(err.contains("discard failure before release"), "{err}");
                    assert!(barrier.contains("fallback discard failed") && barrier.contains("before release"), "{barrier}");
                }
            }
            if !fail_discard {
                assert!(
                    mare_store::SessionFile::open_existing(&path, None).is_ok(),
                    "{mode}: source lock remains held"
                );
            }
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn cancelling_partial_history_expansion_keeps_the_live_session() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "cancel-expand.jsonl",
            &[
                msg("m1", None, "user", "ORIGINAL"),
                msg("m2", Some("m1"), "assistant", "ANSWER"),
                json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
                msg("m3", Some("c1"), "user", "LATEST"),
            ],
        );
        let h = env.host().config(json!({"plugins":{"usage":{"enabled":false}}})).build().await;
        expose(&h);
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(&h, "S:load(nil, TARGET)").await;
        let (id, messages): (String, String) =
            eval(&h, "return S:info(nil).id, mare.json.encode(A:messages(nil))").await;
        let (finished, count): (bool, i64) = eval(
            &h,
            r#"
            local read = mare.store._read_snapshot
            mare.store._read_snapshot = function(...)
                local result = table.pack(read(...))
                mare.task.sleep(200)
                return table.unpack(result, 1, result.n)
            end
            local finished = mare.task.timeout(40, function() S:entries(nil) end)
            mare.store._read_snapshot = read
            return finished, #S:entries(nil)
        "#,
        )
        .await;
        assert!(!finished && count >= 4);
        let after: (String, String) = eval(&h, "return S:info(nil).id, mare.json.encode(A:messages(nil))").await;
        assert_eq!(after, (id, messages));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn expanding_partial_readonly_history_preserves_in_memory_turn() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "readonly-expand.jsonl",
            &[
                msg("m1", None, "user", "ORIGINAL"),
                msg("m2", Some("m1"), "assistant", "ANSWER"),
                json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
                msg("m3", Some("c1"), "user", "LATEST"),
            ],
        );
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(mare_store::lock_path(&path))
            .unwrap();
        lock.try_lock().unwrap();
        let h = env
            .host()
            .faux(json!([{ "text": "MEMORY ANSWER" }]))
            .config(json!({"plugins":{"usage":{"enabled":false}}}))
            .build()
            .await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(&h, "mare.ui.select = function() return 2 end; S:load(nil, TARGET)").await;
        let reads: i64 = eval(
            &h,
            r#"
            local read = mare.store.read
            local n = 0
            mare.store.read = function(...) n = n + 1; return read(...) end
            CM:run(nil, '/fork')
            CM:run(nil, '/clone')
            mare.store.read = read
            return n
        "#,
        )
        .await;
        assert_eq!(reads, 0, "read-only fork commands should refuse before expanding history");
        assert!(notices(&h).await.contains("close the other writer and reopen"));
        h.prompt("MEMORY PROMPT", json!({})).await.unwrap();
        let (leaf, found, history): (String, bool, String) = eval(
            &h,
            r#"
            local leaf = S:leaf(nil)
            local entries = S:entries(nil)
            local found = false
            for _, entry in ipairs(entries) do if entry.id == leaf then found = true end end
            return leaf, found, mare.json.encode(S:path_to(nil, leaf))
        "#,
        )
        .await;
        assert!(
            found && history.contains("MEMORY PROMPT") && history.contains("MEMORY ANSWER"),
            "leaf={leaf}: {history}"
        );
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn readonly_history_uses_bound_snapshot_after_source_replacement() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("readonly-replaced.jsonl", &[
            msg("m1", None, "user", "ORIGINAL"),
            msg("m2", Some("m1"), "assistant", "ANSWER"),
            json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
            msg("m3", Some("c1"), "user", "LATEST"),
        ]);
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true)
            .open(mare_store::lock_path(&path)).unwrap();
        lock.try_lock().unwrap();
        let h = env.host().faux(json!([{ "text": "MEMORY ANSWER" }])).config(json!({"plugins":{"usage":{"enabled":false}}})).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(&h, "mare.ui.select = function() return 2 end; S:load(nil, TARGET)").await;
        h.prompt("MEMORY PROMPT", json!({})).await.unwrap();
        let before: (String, String, String) = eval(&h, "return S:info(nil).id, S:leaf(nil), mare.json.encode(A:messages(nil))").await;
        let replacement = std::fs::read_to_string(&path).unwrap().replace("ORIGINAL", "FORGED").replace("LATEST", "FORGED LATEST");
        std::fs::rename(&path, path.with_extension("moved")).unwrap();
        std::fs::write(&path, replacement).unwrap();
        let (ok, history, id, leaf, messages): (bool, String, String, String, String) = eval(&h, r#"
            local ok, err = pcall(S.entries, S, nil)
            return ok, ok and mare.json.encode(err) or tostring(err), S:info(nil).id, S:leaf(nil), mare.json.encode(A:messages(nil))
        "#).await;
        assert!(ok && history.contains("ORIGINAL") && !history.contains("FORGED"), "{history}");
        assert_eq!((id, leaf, messages), before);
        h.shutdown().await;
    }).await
}

#[cfg(unix)]
#[tokio::test]
async fn readonly_partial_fork_refuses_before_reading_a_replaced_source() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "partial-readonly-race.jsonl",
            &[
                msg("m1", None, "user", "ORIGINAL"),
                msg("m2", Some("m1"), "assistant", "ANSWER"),
                json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
                msg("m3", Some("c1"), "user", "LATEST"),
            ],
        );
        let replacement = std::fs::read_to_string(&path).unwrap().replace("ORIGINAL", "REPLACED");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(mare_store::lock_path(&path))
            .unwrap();
        lock.try_lock().unwrap();
        let h = env.host().config(json!({"plugins":{"usage":{"enabled":false}}})).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(&h, "mare.ui.select = function() return 2 end; S:load(nil, TARGET)").await;
        assert!(eval::<bool>(&h, "return S:info(nil).readonly == true").await);
        // Expanding the partial view must not make its pathname-read history forkable.
        exec(&h, "S:entries(nil)").await;
        exec(
            &h,
            r#"
            READ_CALLED = false
            local read = mare.store.read
            mare.store.read = function(...) READ_CALLED = true; return read(...) end
        "#,
        )
        .await;
        std::fs::rename(&path, path.with_extension("moved")).unwrap();
        std::fs::write(&path, &replacement).unwrap();
        let (ok, error, read): (bool, String, bool) = eval(
            &h,
            r#"
            local ok, err = pcall(S.fork, S, nil, nil, true)
            return ok, tostring(err), READ_CALLED
        "#,
        )
        .await;
        assert!(!ok && error.contains("close the other writer and reopen") && !read, "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), replacement);
        h.shutdown().await;
        drop(lock);
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn initial_locked_fork_refuses_before_reading_and_can_retry_after_unlock() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "initial-locked-race.jsonl",
            &[
                msg("m1", None, "user", "ORIGINAL"),
                msg("m2", Some("m1"), "assistant", "ANSWER"),
                json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
                msg("m3", Some("c1"), "user", "LATEST"),
            ],
        );
        let replacement = std::fs::read_to_string(&path).unwrap().replace("ANSWER", "FORGED");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(mare_store::lock_path(&path))
            .unwrap();
        lock.try_lock().unwrap();
        let h = env.host().config(json!({"plugins":{"usage":{"enabled":false}}})).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            mare.ui.select = function() return 1 end
            READ_CALLED = false
            local read = mare.store.read
            mare.store.read = function(...) READ_CALLED = true; return read(...) end
        "#,
        )
        .await;
        std::fs::rename(&path, path.with_extension("moved")).unwrap();
        std::fs::write(&path, &replacement).unwrap();
        let (ok, error, read): (bool, String, bool) = eval(
            &h,
            r#"
            local ok, err = pcall(S.load, S, nil, TARGET)
            return ok, tostring(err), READ_CALLED
        "#,
        )
        .await;
        assert!(!ok && error.contains("close the other writer and reopen") && !read, "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), replacement);
        drop(lock);
        let fork_path: String = eval(&h, "S:load(nil, TARGET); S:fork(nil, nil, true); return S:info(nil).path").await;
        assert!(std::fs::read_to_string(fork_path).unwrap().contains("FORGED"));
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn initial_damaged_fork_refuses_before_reading_a_replaced_source() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "damaged-fork-race.jsonl",
            &[msg("m1", None, "user", "ORIGINAL"), msg("m2", Some("m1"), "assistant", "ANSWER")],
        );
        let mut body = std::fs::read_to_string(&path).unwrap();
        let offset = body.lines().take(2).map(|line| line.len() + 1).sum();
        body.insert_str(offset, "invalid json\n");
        std::fs::write(&path, &body).unwrap();
        let replacement = body.replace("ORIGINAL", "FORGED");
        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            mare.ui.select = function(o) assert(#o.items == 1 and o.items[1].label == 'View read-only'); return nil end
            READ_CALLED = false
            local read = mare.store.read
            mare.store.read = function(...) READ_CALLED = true; return read(...) end
        "#,
        )
        .await;
        std::fs::rename(&path, path.with_extension("moved")).unwrap();
        std::fs::write(&path, &replacement).unwrap();
        let (ok, error, read): (bool, String, bool) = eval(
            &h,
            r#"
            local ok, err = pcall(S.load, S, nil, TARGET)
            return ok, tostring(err), READ_CALLED
        "#,
        )
        .await;
        assert!(!ok && error.contains("cancelled") && !read, "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), replacement);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn partial_fork_preserves_the_resumed_shell_directory() {
    local(async {
        let env = TestEnv::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = dunce::canonicalize(elsewhere.path()).unwrap();
        let shell = other.join("sub");
        std::fs::create_dir(&shell).unwrap();
        let path = env.write_session(
            "partial-cwd.jsonl",
            &[
                msg("m1", None, "user", "ORIGINAL"),
                msg("m2", Some("m1"), "assistant", "ANSWER"),
                json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
                msg("m3", Some("c1"), "user", "LATEST"),
                json!({"type":"custom", "kind":"working-directory/change", "data":{"to":shell}}),
            ],
        );
        let body = std::fs::read_to_string(&path).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&path, body).unwrap();
        let pwd = if cfg!(windows) { "pwd -W" } else { "pwd -P" };
        let h = env
            .host()
            .faux(json!([{ "tool_calls": [{ "name": "bash", "arguments": { "command": pwd } }] }, { "text": "DONE" }]))
            .config(json!({"plugins":{"usage":{"enabled":false}, "session":{"resume_cwd":"session"}}}))
            .build()
            .await;
        expose(&h);
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (load_cwd, fork_cwd): (String, String) = eval(
            &h,
            r#"
            local last = ''
            C:on('session/loaded', function(e) last = e.shell_cwd or '' end)
            S:load(nil, TARGET)
            local loaded = last
            S:fork(nil, nil, true)
            return loaded, last
        "#,
        )
        .await;
        assert_eq!(load_cwd, shell.to_string_lossy());
        assert_eq!(fork_cwd, shell.to_string_lossy());
        h.prompt("check the shell directory", json!({})).await.unwrap();
        let messages: String = eval(&h, "return mare.json.encode(A:messages(nil))").await;
        let messages: serde_json::Value = serde_json::from_str(&messages).unwrap();
        let result = messages.as_array().unwrap().iter().find(|m| m["role"] == "tool_result").unwrap();
        assert_eq!(result["is_error"], false, "{result}");
        let output = result["details"]["output"].as_str().unwrap().trim();
        assert_eq!(dunce::canonicalize(output).unwrap(), shell, "{result}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cancelled_fork_does_not_mutate_original_images() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "SEED" }])).build().await;
        expose(&h);
        let imgs = json!([
            { "type":"image", "mime":"image/png", "data":"SU1BR0Ux" },
            { "type":"image", "mime":"image/png", "data":"SU1BR0Uy" }
        ]);
        h.prompt("IMAGES", json!({"images":imgs})).await.unwrap();
        let (finished, entered, image_type): (bool, bool, String) = eval(
            &h,
            r#"
            local entries = S:entries(nil)
            local message
            for _, e in ipairs(entries) do
                if e.type == 'message' and e.message.role == 'user' then message = e.message; break end
            end
            local images = {}
            for _, b in ipairs(message.content) do if b.type == 'image' then images[#images+1] = b end end
            assert(#images == 2)
            local reserve = mare.store._reserve_staging_attachments
            WRITE_WAITING = false
            mare.store._reserve_staging_attachments = function(...)
                local stage = reserve(...)
                return { _write = function(_, ...) WRITE_WAITING = true; mare.task.sleep(500); return stage:_write(...) end,
                         close = function() return stage:close() end }
            end
            local finished = mare.task.timeout(80, function() S:fork(nil, nil, true) end)
            mare.store._reserve_staging_attachments = reserve
            return finished, WRITE_WAITING, images[1].type
        "#,
        )
        .await;
        assert!(!finished && entered);
        assert_eq!(image_type, "image", "snapshot hydration must not mutate the active message");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn fork_refuses_to_reread_an_unbound_source_attachment() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "SEED" }])).build().await;
        expose(&h);
        h.prompt("IMAGE", json!({"images":[{"type":"image","mime":"image/png","data":"T1JJR0lOQUw="}]})).await.unwrap();
        let old_path: String = eval(&h, "return S:info(nil).path").await;
        let attachments = std::path::PathBuf::from(format!("{}.attachments", old_path.strip_suffix(".jsonl").unwrap()));
        std::fs::create_dir_all(&attachments).unwrap();
        std::fs::write(attachments.join("forged.png"), b"FORGED").unwrap();
        let (ok, error, loaded_ok, loaded_error, reads): (bool, String, bool, String, i64) = eval(&h, r#"
            for _, entry in ipairs(S:entries(nil)) do
                if entry.type == 'message' and entry.message.role == 'user' then
                    for _, block in ipairs(entry.message.content) do
                        if block.type == 'image' then block.attachment = 'forged.png'; block.data = nil end
                    end
                end
            end
            local reads = 0
            local original = mare.fs.read
            mare.fs.read = function(path, ...) if path:find('forged.png', 1, true) then reads = reads + 1 end; return original(path, ...) end
            local ok, err = pcall(S.fork, S, nil, nil, true)
            for _, entry in ipairs(S:entries(nil)) do
                if entry.type == 'message' and entry.message.role == 'user' then
                    for _, block in ipairs(entry.message.content) do
                        if block.attachment then block.data = 'Rk9SR0VE' end
                    end
                end
            end
            local loaded_ok, loaded_err = pcall(S.fork, S, nil, nil, true)
            mare.fs.read = original
            return ok, tostring(err), loaded_ok, tostring(loaded_err), reads
        "#).await;
        assert!(!ok && error.contains("attachment") && reads == 0, "{error}; reads={reads}");
        assert!(!loaded_ok && loaded_error.contains("attachment"), "{loaded_error}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn fork_path_collision_never_changes_existing_session_attachments() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "SEED" }])).build().await;
        expose(&h);
        let image = json!([{ "type":"image", "mime":"image/png", "data":"TkVXLUlNQUdF" }]);
        h.prompt("IMAGE", json!({"images":image})).await.unwrap();
        let old: String = eval(&h, "return S:info(nil).path").await;
        let dir = std::path::Path::new(&old).parent().unwrap();
        let collision = dir.join("collision_known123.jsonl");
        let body = "{\"type\":\"session\",\"version\":2,\"id\":\"existing\"}\n";
        std::fs::write(&collision, body).unwrap();
        let attachments = dir.join("collision_known123.attachments");
        std::fs::create_dir(&attachments).unwrap();
        std::fs::write(attachments.join("keep"), "existing").unwrap();
        let (ok, err): (bool, String) = eval(
            &h,
            r#"
            local date = mare.date
            mare.date = function() return 'collision' end
            local ok, err = pcall(S.fork, S, nil, nil, true, {id='known123'})
            mare.date = date
            return ok, tostring(err)
        "#,
        )
        .await;
        assert!(!ok && err.contains("already exists"), "{err}");
        assert_eq!(std::fs::read_to_string(&collision).unwrap(), body);
        let names: Vec<_> = std::fs::read_dir(&attachments).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names, [std::ffi::OsString::from("keep")]);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn fork_moves_staged_image_attachments_and_can_resume_them() {
    local(async {
        let env = TestEnv::new().await;
        let data = "U1RBR0VELUlNQUdF";
        let h = env.host().faux(json!([{ "text": "SEED" }])).build().await;
        expose(&h);
        h.prompt("IMAGE", json!({"images":[{"type":"image", "mime":"image/png", "data":data}]})).await.unwrap();
        let fork_path: String = eval(&h, "S:fork(nil, nil, true); return S:info(nil).path").await;
        h.shutdown().await;
        let body = std::fs::read_to_string(&fork_path).unwrap();
        assert!(!body.contains(data) && body.contains("attachment"), "{body}");
        let dir = format!("{}.attachments", fork_path.trim_end_matches(".jsonl"));
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(&files[0]).unwrap(), b"STAGED-IMAGE");
        let h = env.host().build().await;
        expose(&h);
        global(&h, "FORK_PATH", fork_path);
        let restored: String = eval(
            &h,
            r#"
            S:load(nil, FORK_PATH)
            for _, m in ipairs(A:messages(nil)) do
                for _, b in ipairs(m.content or {}) do if b.type == 'image' then return b.data end end
            end
            return 'missing'
        "#,
        )
        .await;
        assert_eq!(restored, data);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn aborting_fork_task_releases_its_staging_directory() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "SEED" }, { "text": "NEXT" }])).build().await;
        expose(&h);
        h.prompt("IMAGE", json!({"images":[{"type":"image", "mime":"image/png", "data":"SU1BR0U="}]})).await.unwrap();
        let (id, path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
        let (entered, switching, after): (bool, bool, String) = eval(&h, r#"
            WRITE_WAITING = false
            local reserve = mare.store._reserve_staging_attachments
            mare.store._reserve_staging_attachments = function(...)
                local stage = reserve(...)
                return { _write = function(_, ...) WRITE_WAITING = true; mare.task.sleep(500); return stage:_write(...) end,
                         close = function() return stage:close() end }
            end
            local task = mare.task.spawn(function() S:fork(nil, nil, true) end)
            while not WRITE_WAITING do mare.task.sleep(5) end
            task:abort()
            pcall(task.wait, task)
            mare.store._reserve_staging_attachments = reserve
            return WRITE_WAITING, S:switching(nil), S:info(nil).id
        "#).await;
        assert!(entered && !switching);
        assert_eq!(after, id);
        let dir = std::path::Path::new(&path).parent().unwrap();
        assert!(std::fs::read_dir(dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains(".u1-")));
        assert_eq!(h.prompt("AFTER", json!({})).await.unwrap()["text"], "NEXT");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn fork_rejects_an_existing_orphan_attachment_directory() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "SEED" }])).build().await;
        expose(&h);
        h.prompt("IMAGE", json!({"images":[{"type":"image", "mime":"image/png", "data":"TkVXLUlNQUdF"}]}))
            .await
            .unwrap();
        let old: String = eval(&h, "return S:info(nil).path").await;
        let dir = std::path::Path::new(&old).parent().unwrap();
        let collision = dir.join("orphan_known123.jsonl");
        let attachments = dir.join("orphan_known123.attachments");
        std::fs::create_dir(&attachments).unwrap();
        std::fs::write(attachments.join("keep"), "existing").unwrap();
        let (ok, err): (bool, String) = eval(
            &h,
            r#"
            local date = mare.date
            mare.date = function() return 'orphan' end
            local ok, err = pcall(S.fork, S, nil, nil, true, {id='known123'})
            mare.date = date
            return ok, tostring(err)
        "#,
        )
        .await;
        assert!(!ok && err.contains("attachment directory already exists"), "{err}");
        assert!(!collision.exists());
        let names: Vec<_> = std::fs::read_dir(&attachments).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names, [std::ffi::OsString::from("keep")]);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn concurrent_agent_context_replacement_invalidates_prepared_switch() {
    local(async {
        let env = TestEnv::new().await;
        let target = env.write_session("context-race.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let target_before = std::fs::read_to_string(&target).unwrap();
        let h = env.host().faux(json!([{ "text": "SEED" }, { "text": "AFTER" }])).build().await;
        expose(&h);
        h.prompt("BEFORE", json!({})).await.unwrap();
        let old_id: String = eval(&h, "return S:info(nil).id").await;
        global(&h, "TARGET", target.to_string_lossy().to_string());
        exec(&h, r#"
            READ_WAITING = false
            local original = mare.store._read_tail_snapshot
            mare.store._read_tail_snapshot = function(...) READ_WAITING = true; mare.task.sleep(200); return original(...) end
        "#).await;
        let loader = h.clone();
        let loading = tokio::task::spawn_local(async move {
            eval::<(bool, String)>(&loader, "local ok, e = pcall(S.load, S, nil, TARGET); return ok, tostring(e)").await
        });
        wait_until(5, "target read", || { let h = h.clone(); async move { eval::<bool>(&h, "return READ_WAITING").await } }).await;
        exec(&h, "A:set_messages(nil, {{role='user', content={{type='text', text='REPLACEMENT'}}}})").await;
        let (ok, err) = loading.await.unwrap();
        assert!(!ok && err.contains("agent") && err.contains("changed"), "{err}");
        let (id, messages): (String, String) = eval(&h, "return S:info(nil).id, mare.json.encode(A:messages(nil))").await;
        assert_eq!(id, old_id);
        assert!(messages.contains("REPLACEMENT") && !messages.contains("TARGET"), "{messages}");
        assert_eq!(std::fs::read_to_string(target).unwrap(), target_before);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn in_place_agent_state_mutation_invalidates_prepared_switch() {
    local(async {
        for (field, mutation) in [
            ("messages", "A:messages(nil)[1].content[1].text = 'MUTATED'"),
            ("queue", "A:queued(nil).follow[1].text = 'MUTATED'"),
        ] {
            let env = TestEnv::new().await;
            let target = env.write_session("in-place-race.jsonl", &[msg("m1", None, "user", "TARGET")]);
            let original = std::fs::read(&target).unwrap();
            let h = env.host().faux(json!([{ "text": "SEED" }])).build().await;
            expose(&h);
            h.prompt("BEFORE", json!({})).await.unwrap();
            exec(&h, "A:set_queued(nil, {follow={{text='QUEUED'}}})").await;
            let id: String = eval(&h, "return S:info(nil).id").await;
            global(&h, "TARGET", target.to_string_lossy().to_string());
            exec(&h, r#"
                READ_WAITING = false
                local original = mare.store._read_tail_snapshot
                mare.store._read_tail_snapshot = function(...) READ_WAITING = true; mare.task.sleep(200); return original(...) end
            "#).await;
            let loader = h.clone();
            let loading = tokio::task::spawn_local(async move {
                eval::<(bool, String)>(&loader, "local ok, e = pcall(S.load, S, nil, TARGET); return ok, tostring(e)").await
            });
            wait_until(5, "target read", || { let h = h.clone(); async move { eval::<bool>(&h, "return READ_WAITING").await } }).await;
            exec(&h, mutation).await;
            let (ok, err) = loading.await.unwrap();
            assert!(!ok && err.contains("agent") && err.contains("changed"), "{field}: {err}");
            assert_eq!(eval::<String>(&h, "return S:info(nil).id").await, id);
            let state: String = eval(&h, if field == "messages" { "return mare.json.encode(A:messages(nil))" } else { "return mare.json.encode(A:queued(nil))" }).await;
            assert!(state.contains("MUTATED"), "{field}: {state}");
            assert_eq!(std::fs::read(target).unwrap(), original);
            h.shutdown().await;
        }
    }).await
}

#[tokio::test]
async fn agent_provider_replacement_invalidates_prepared_switch() {
    local(async {
        let env = TestEnv::new().await;
        let target = env.write_session("provider-race.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let original = std::fs::read(&target).unwrap();
        let h = env.host().faux(json!([{ "text": "SEED" }])).build().await;
        expose(&h);
        h.prompt("BEFORE", json!({})).await.unwrap();
        let id: String = eval(&h, "return S:info(nil).id").await;
        global(&h, "TARGET", target.to_string_lossy().to_string());
        exec(&h, r#"
            READ_WAITING = false
            local original = mare.store._read_tail_snapshot
            mare.store._read_tail_snapshot = function(...) READ_WAITING = true; mare.task.sleep(200); return original(...) end
        "#).await;
        let loader = h.clone();
        let loading = tokio::task::spawn_local(async move {
            eval::<(bool, String)>(&loader, "local ok, e = pcall(S.load, S, nil, TARGET); return ok, tostring(e)").await
        });
        wait_until(5, "target read", || { let h = h.clone(); async move { eval::<bool>(&h, "return READ_WAITING").await } }).await;
        exec(&h, r#"
            local replacement = setmetatable({
                busy = function() return false end,
                session_revision = function() return {} end,
                adopt_session = function() REPLACEMENT_ADOPTED = true end,
            }, {__index = function() return function() end end})
            C:provide('agent', replacement)
        "#).await;
        let (ok, err) = loading.await.unwrap();
        assert!(!ok && err.contains("agent") && err.contains("changed"), "{err}");
        assert_eq!(eval::<String>(&h, "return S:info(nil).id").await, id);
        assert_eq!(std::fs::read(target).unwrap(), original);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn in_place_session_entry_mutation_invalidates_prepared_switch() {
    local(async {
        let env = TestEnv::new().await;
        let target = env.write_session("session-entry-race.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let original = std::fs::read(&target).unwrap();
        let h = env.host().faux(json!([{ "text": "SEED" }])).build().await;
        expose(&h);
        h.prompt("BEFORE", json!({})).await.unwrap();
        exec(&h, "ENTRIES = S:entries(nil); ENTRIES[1].race_marker = {value='ORIGINAL'}").await;
        let id: String = eval(&h, "return S:info(nil).id").await;
        global(&h, "TARGET", target.to_string_lossy().to_string());
        exec(&h, r#"
            READ_WAITING = false
            local original = mare.store._read_tail_snapshot
            mare.store._read_tail_snapshot = function(...) READ_WAITING = true; mare.task.sleep(200); return original(...) end
        "#).await;
        let loader = h.clone();
        let loading = tokio::task::spawn_local(async move {
            eval::<(bool, String)>(&loader, "local ok, e = pcall(S.load, S, nil, TARGET); return ok, tostring(e)").await
        });
        wait_until(5, "target read", || { let h = h.clone(); async move { eval::<bool>(&h, "return READ_WAITING").await } }).await;
        exec(&h, "ENTRIES[1].race_marker.value = 'MUTATED'").await;
        let (ok, err) = loading.await.unwrap();
        assert!(!ok && err.contains("active session changed"), "{err}");
        assert_eq!(eval::<String>(&h, "return S:info(nil).id").await, id);
        assert_eq!(eval::<String>(&h, "return S:entries(nil)[1].race_marker.value").await, "MUTATED");
        assert_eq!(std::fs::read(target).unwrap(), original);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn yielding_agent_method_lookup_cannot_cross_publication_boundary() {
    local(async {
        let env = TestEnv::new().await;
        let target = env.write_session("yield-lookup.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let original = std::fs::read(&target).unwrap();
        let h = env.host().faux(json!([{ "text": "SEED" }, { "text": "AFTER" }])).build().await;
        expose(&h);
        h.prompt("BEFORE", json!({})).await.unwrap();
        let (id, old_path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
        global(&h, "TARGET", target.to_string_lossy().to_string());
        exec(&h, r#"
            READ_WAITING = false
            local original = mare.store._read_tail_snapshot
            mare.store._read_tail_snapshot = function(...) READ_WAITING = true; mare.task.sleep(200); return original(...) end
        "#).await;
        let loader = h.clone();
        let loading = tokio::task::spawn_local(async move {
            eval::<(bool, String)>(&loader, "local ok, e = pcall(S.load, S, nil, TARGET); return ok, tostring(e)").await
        });
        wait_until(5, "target read", || { let h = h.clone(); async move { eval::<bool>(&h, "return READ_WAITING").await } }).await;
        exec(&h, r#"
            ORIGINAL_ADOPT = A.adopt_session
            A.adopt_session = nil
            setmetatable(A, {__index = function(_, key)
                if key == 'adopt_session' then mare.task.sleep(100); return ORIGINAL_ADOPT end
            end})
        "#).await;
        let (ok, err) = loading.await.unwrap();
        exec(&h, "setmetatable(A, nil); A.adopt_session = ORIGINAL_ADOPT").await;
        assert!(!ok && err.contains("yield"), "{err}");
        assert_eq!(eval::<String>(&h, "return S:info(nil).id").await, id);
        assert_eq!(std::fs::read(target).unwrap(), original);
        assert!(h.prompt("CONTINUED", json!({})).await.is_err());
        assert!(eval::<bool>(&h, "return S:switching(nil)").await);
        h.shutdown().await;
        assert!(!std::fs::read_to_string(old_path).unwrap().contains("CONTINUED"));
    }).await
}

#[cfg(unix)]
#[tokio::test]
async fn reloading_current_session_rejects_path_replaced_during_read() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
        expose(&h);
        h.prompt("BEFORE", json!({})).await.unwrap();
        let (id, path, messages): (String, String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path, mare.json.encode(A:messages(nil))").await;
        global(&h, "TARGET", path.clone());
        exec(&h, r#"
            READ_WAITING = false
            local original = mare.store._read_tail_snapshot
            mare.store._read_tail_snapshot = function(...) local result = table.pack(original(...)); READ_WAITING = true; mare.task.sleep(200); return table.unpack(result, 1, result.n) end
        "#).await;
        let loader = h.clone();
        let loading = tokio::task::spawn_local(async move {
            eval::<(bool, String)>(&loader, "local ok, e = pcall(S.load, S, nil, TARGET); return ok, tostring(e)").await
        });
        wait_until(5, "target read", || { let h = h.clone(); async move { eval::<bool>(&h, "return READ_WAITING").await } }).await;
        let moved = format!("{path}.moved");
        std::fs::rename(&path, &moved).unwrap();
        let replacement = b"{\"type\":\"session\",\"version\":2,\"id\":\"replacement\"}\n";
        std::fs::write(&path, replacement).unwrap();
        let (ok, err) = loading.await.unwrap();
        assert!(!ok && err.contains("file changed"), "{err}");
        assert_eq!(eval::<String>(&h, "return S:info(nil).id").await, id);
        assert_eq!(eval::<String>(&h, "return mare.json.encode(A:messages(nil))").await, messages);
        assert_eq!(std::fs::read(&path).unwrap(), replacement);
        h.shutdown().await;
    }).await
}

#[cfg(unix)]
#[tokio::test]
async fn loading_another_session_rejects_replaced_target_or_lock() {
    local(async {
        for replace_lock in [false, true] {
            let env = TestEnv::new().await;
            let target = env.write_session("target-identity.jsonl", &[msg("m1", None, "user", "TARGET")]);
            let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
            expose(&h);
            h.prompt("BEFORE", json!({})).await.unwrap();
            let old_id: String = eval(&h, "return S:info(nil).id").await;
            global(&h, "TARGET", target.to_string_lossy().to_string());
            exec(
                &h,
                r#"
                READ_WAITING = false
                local original = mare.store._read_tail_snapshot
                mare.store._read_tail_snapshot = function(...)
                    local result = table.pack(original(...))
                    READ_WAITING = true
                    mare.task.sleep(200)
                    return table.unpack(result, 1, result.n)
                end
            "#,
            )
            .await;
            let loader = h.clone();
            let loading = tokio::task::spawn_local(async move {
                eval::<(bool, String)>(&loader, "local ok, e = pcall(S.load, S, nil, TARGET); return ok, tostring(e)")
                    .await
            });
            wait_until(5, "target read", || {
                let h = h.clone();
                async move { eval::<bool>(&h, "return READ_WAITING").await }
            })
            .await;
            let path = if replace_lock { mare_store::lock_path(&target) } else { target.clone() };
            let moved = path.with_extension("moved");
            std::fs::rename(&path, &moved).unwrap();
            std::fs::write(&path, b"replacement").unwrap();
            let (ok, err) = loading.await.unwrap();
            assert!(!ok && err.contains("file changed"), "lock={replace_lock}: {err}");
            assert_eq!(eval::<String>(&h, "return S:info(nil).id").await, old_id);
            assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
            h.shutdown().await;
        }
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn fork_rejects_target_or_lock_replaced_during_revision_check() {
    local(async {
        for replace_lock in [false, true] {
            let env = TestEnv::new().await;
            let replacement_path = env.cwd.join("replacement-file");
            std::fs::write(&replacement_path, b"replacement").unwrap();
            let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
            expose(&h);
            h.prompt("BEFORE", json!({})).await.unwrap();
            let (id, old_path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
            global(&h, "REPLACE_LOCK", replace_lock);
            global(&h, "REPLACEMENT", replacement_path.to_string_lossy().to_string());
            let (ok, error, replaced): (bool, String, String) = eval(
                &h,
                r#"
                local target
                local open = mare.store.open
                mare.store.open = function(path, opts)
                    local file = open(path, opts)
                    if opts and opts.create_new then target = path end
                    return file
                end
                local original = A.check_session_revision
                local replaced
                A.check_session_revision = function(...)
                    if target and not replaced then
                        replaced = REPLACE_LOCK and (target .. '.lock') or target
                        mare.fs.rename(replaced, replaced .. '.moved')
                        mare.fs.rename(REPLACEMENT, replaced)
                    end
                    return original(...)
                end
                local ok, err = pcall(S.fork, S, nil, nil, true)
                A.check_session_revision = original
                mare.store.open = open
                return ok, tostring(err), replaced or ''
            "#,
            )
            .await;
            assert!(!ok && error.contains("file changed"), "lock={replace_lock}: {error}");
            assert!(!replaced.is_empty());
            assert_eq!(std::fs::read(replaced).unwrap(), b"replacement");
            assert_eq!(eval::<String>(&h, "return S:info(nil).id").await, id);
            assert!(h.prompt("AFTER", json!({})).await.is_ok());
            assert!(std::fs::read_to_string(old_path).unwrap().contains("AFTER"));
            h.shutdown().await;
        }
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn fork_target_replaced_during_adoption_poison_barrier_blocks_turns() {
    local(async {
        let env = TestEnv::new().await;
        let replacement = env.cwd.join("replacement-file");
        std::fs::write(&replacement, b"replacement").unwrap();
        let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
        expose(&h);
        h.prompt("BEFORE", json!({})).await.unwrap();
        global(&h, "REPLACEMENT", replacement.to_string_lossy().to_string());
        let (ok, error, switching, replaced): (bool, String, bool, String) = eval(
            &h,
            r#"
            local target
            local open = mare.store.open
            mare.store.open = function(path, opts)
                local file = open(path, opts)
                if opts and opts.create_new then target = path end
                return file
            end
            local original = A.adopt_session
            A.adopt_session = function(...)
                original(...)
                mare.fs.rename(target, target .. '.moved')
                mare.fs.rename(REPLACEMENT, target)
            end
            local ok, err = pcall(S.fork, S, nil, nil, true)
            A.adopt_session = original
            mare.store.open = open
            return ok, tostring(err), S:switching(nil), target
        "#,
        )
        .await;
        assert!(!ok && error.contains("target file changed") && switching, "{error}");
        assert_eq!(std::fs::read(replaced).unwrap(), b"replacement");
        assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn fork_of_reloaded_persisted_image_refuses_unbound_attachment() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "OK" }])).build().await;
        expose(&h);
        h.prompt("IMAGE", json!({"images":[{"type":"image", "mime":"image/png", "data":"SU1BR0U="}]})).await.unwrap();
        let (ok, error): (bool, String) = eval(
            &h,
            r#"
          local path = S:info(nil).path
          S:load(nil, path)
          local ok, err = pcall(S.fork, S, nil, nil, true)
          return ok, tostring(err)
        "#,
        )
        .await;
        assert!(!ok && error.contains("attachment"), "{error}");
        h.shutdown().await;
    })
    .await
}
