//! Resuming: restored state, damaged or locked sessions, read-only views, id and name matching.

use super::*;

#[tokio::test]
async fn resume_restores_the_sessions_model_effort_and_queued_inputs() {
    local(async {
        let env = TestEnv::new().await;
        // no `model` in the host config: a config model would count as --model (which wins)
        let cfg = json!({ "plugins": { "provider-faux": { "script_json": json!([{ "text": "a" }, { "text": "b" }]).to_string() } } });
        let h = env.host().config(cfg.clone()).build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        h.prompt("hi", json!({})).await.unwrap();
        exec(
            &h,
            r#"L:set_model(nil, "faux/echo2") L:set_model(nil, "faux/echo")
          L:set_effort(nil, "high") A:follow_up(nil, "queued while busy")"#,
        )
        .await;
        h.shutdown().await;
        // the saved default moves on; the session keeps what it used
        let h = env.host().config(cfg.clone()).build().await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, r#"L:set_model(nil, "faux/echo") L:set_effort(nil, "low") L:set_model(nil, "faux/echo2")"#).await;
        h.shutdown().await;

        let h = env.host().config(cfg).resume().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        let (model, effort, queued): (String, String, String) =
            eval(&h, "return L:current(nil).ref, L:raw_effort(nil), (A:queued(nil).follow[1] or {}).text or ''").await;
        assert_eq!((model.as_str(), effort.as_str()), ("faux/echo", "high"));
        assert_eq!(queued, "queued while busy", "queued input restored after the restart");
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
        assert!(err.contains("damaged") && err.contains("read-only") && err.contains("back up or repair"), "{err}");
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

/// A read-only view (the session is locked by another process) is a calm state: one notice
/// when it opens, then turns run in memory with no write-failed error per turn; a tool with
/// side effects is refused with a result explaining that a completed snapshot can be forked, read-only tools still run, and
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
        assert!(
            n.contains("fork a completed snapshot")
                && n.contains("back up or repair")
                && !n.contains("close any other writer")
                && !n.contains("/fork"),
            "{n}"
        );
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
        assert!(
            write.contains("read-only view")
                && write.contains("fork a completed snapshot")
                && write.contains("back up or repair")
                && !write.contains("/fork"),
            "{write}"
        );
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

#[tokio::test]
async fn readonly_choice_for_other_directory_keeps_complete_bound_history() {
    local(async {
        for covers_leaf in [true, false] {
            let env = TestEnv::new().await;
            let elsewhere = tempfile::tempdir().unwrap();
            let other = dunce::canonicalize(elsewhere.path()).unwrap();
            let last = if covers_leaf { Some("c1") } else { Some("m1") };
            let path = env.write_session(
                "other-readonly.jsonl",
                &[
                    msg("m1", None, "user", "ORIGINAL"),
                    msg("m2", Some("m1"), "assistant", "ANSWER"),
                    json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
                    msg("m3", last, "user", "LATEST"),
                ],
            );
            let body = std::fs::read_to_string(&path).unwrap().replacen(
                &serde_json::to_string(&env.cwd).unwrap(),
                &serde_json::to_string(&other).unwrap(),
                1,
            );
            std::fs::write(&path, body).unwrap();
            let h = env.host().build().await;
            expose(&h);
            fake_ui(&h).await;
            let rows_before = index_rows();
            let ix = mare_store::index::ready(&mare_shared::paths::sessions_dir()).unwrap();
            let checkpoint_before = ix.lock().unwrap().checkpoint(&path).unwrap();
            global(&h, "TARGET", path.to_string_lossy().to_string());
            let (ok, entries): (bool, String) = eval(
                &h,
                r#"
                mare.ui.select = function() return 3 end
                S:load(nil, TARGET)
                local ok, e = pcall(S.entries, S, nil)
                return ok, ok and mare.json.encode(e) or tostring(e)
            "#,
            )
            .await;
            assert!(
                ok && entries.contains("ORIGINAL") && entries.contains("LATEST"),
                "covers={covers_leaf}: {entries}"
            );
            assert!(eval::<bool>(&h, "return S:info(nil).readonly == true").await);
            assert_eq!(index_rows(), rows_before, "read-only conversion must not write the index");
            assert_eq!(ix.lock().unwrap().checkpoint(&path).unwrap(), checkpoint_before);
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn cancelling_directory_choice_discards_unactivated_target_without_checkpoint() {
    local(async {
        let env = TestEnv::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = dunce::canonicalize(elsewhere.path()).unwrap();
        let path = env.write_session("cancel-other.jsonl", &[msg("m1", None, "user", "ORIGINAL")]);
        let body = std::fs::read_to_string(&path).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&path, &body).unwrap();
        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let rows_before = index_rows();
        let ix = mare_store::index::ready(&mare_shared::paths::sessions_dir()).unwrap();
        let checkpoint_before = ix.lock().unwrap().checkpoint(&path).unwrap();
        let before: String = eval(&h, "return S:info(nil).id").await;
        let finished: bool = eval(
            &h,
            r#"
            mare.ui.select = function() mare.task.sleep(200); return 3 end
            return mare.task.timeout(40, function() S:load(nil, TARGET) end)
        "#,
        )
        .await;
        assert!(!finished);
        assert_eq!(eval::<String>(&h, "return S:info(nil).id").await, before);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        assert_eq!(index_rows(), rows_before);
        assert_eq!(ix.lock().unwrap().checkpoint(&path).unwrap(), checkpoint_before);
        assert!(mare_store::SessionFile::open_existing(&path, None).is_ok());
        let (ok, err): (bool, String) = eval(
            &h,
            r#"
            local read = mare.store.read_tail_snapshot
            mare.store.read_tail_snapshot = function() error('injected tail failure') end
            local ok, err = pcall(S.load, S, nil, TARGET)
            mare.store.read_tail_snapshot = read
            return ok, tostring(err)
        "#,
        )
        .await;
        assert!(!ok && err.contains("injected tail failure"), "{err}");
        assert_eq!(index_rows(), rows_before);
        assert_eq!(ix.lock().unwrap().checkpoint(&path).unwrap(), checkpoint_before);
        assert!(mare_store::SessionFile::open_existing(&path, None).is_ok());
        h.shutdown().await;
    })
    .await
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn readonly_target_is_discarded_before_completion_can_fail() {
    local(async {
        for after_registration in [false, true] {
            let env = TestEnv::new().await;
            let elsewhere = tempfile::tempdir().unwrap();
            let other = dunce::canonicalize(elsewhere.path()).unwrap();
            let path = env.write_session("readonly-completion.jsonl", &[msg("m1", None, "user", "ORIGINAL")]);
            let body = std::fs::read_to_string(&path).unwrap().replacen(
                &serde_json::to_string(&env.cwd).unwrap(),
                &serde_json::to_string(&other).unwrap(),
                1,
            );
            std::fs::write(&path, &body).unwrap();
            let h = env.host().build().await;
            expose(&h);
            fake_ui(&h).await;
            global(&h, "TARGET", path.to_string_lossy().to_string());
            let rows_before = index_rows();
            let ix = mare_store::index::ready(&mare_shared::paths::sessions_dir()).unwrap();
            let checkpoint_before = ix.lock().unwrap().checkpoint(&path).unwrap();
            if after_registration {
                mare_binding::exec_gate::fail_next_session_completion_wrap(h.lua());
            } else {
                mare_binding::exec_gate::fail_next_session_completion(h.lua());
            }
            let (ok, err): (bool, String) = eval(
                &h,
                r#"
                mare.ui.select = function() return 3 end
                local ok, err = pcall(S.load, S, nil, TARGET)
                collectgarbage('collect')
                return ok, tostring(err)
            "#,
            )
            .await;
            assert!(!ok && err.contains("completion"), "{err}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
            assert_eq!(index_rows(), rows_before);
            assert_eq!(ix.lock().unwrap().checkpoint(&path).unwrap(), checkpoint_before);
            assert!(mare_store::SessionFile::open_existing(&path, None).is_ok(), "target lock remains held");
            h.shutdown().await;
        }
    })
    .await
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn readonly_target_discard_failure_poison_barrier_preserves_index_and_unlocks() {
    local(async {
        let env = TestEnv::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = dunce::canonicalize(elsewhere.path()).unwrap();
        let path = env.write_session("readonly-discard-error.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let body = std::fs::read_to_string(&path).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&path, &body).unwrap();
        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let rows_before = index_rows();
        let ix = mare_store::index::ready(&mare_shared::paths::sessions_dir()).unwrap();
        let checkpoint_before = ix.lock().unwrap().checkpoint(&path).unwrap();
        mare_binding::exec_gate::fail_session_journal_ops(h.lua(), 0, false, true);
        let (ok, error, switching): (bool, String, bool) = eval(
            &h,
            r#"
            mare.ui.select = function() return 3 end
            local ok, err = pcall(S.load, S, nil, TARGET)
            return ok, tostring(err), S:switching(nil)
        "#,
        )
        .await;
        assert!(!ok && error.contains("discard failed"), "{error}");
        assert!(switching, "discard failure after agent adoption must poison the barrier");
        assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        assert_eq!(index_rows(), rows_before);
        assert_eq!(ix.lock().unwrap().checkpoint(&path).unwrap(), checkpoint_before);
        assert!(mare_store::SessionFile::open_existing(&path, None).is_ok());
        h.shutdown().await;
    })
    .await
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn readonly_source_lock_survives_old_session_close_until_publication() {
    local(async {
        use std::sync::mpsc;
        use std::time::Duration;
        let env = TestEnv::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = dunce::canonicalize(elsewhere.path()).unwrap();
        let path = env.write_session("readonly-publish-lock.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let body = std::fs::read_to_string(&path).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&path, &body).unwrap();
        let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        h.prompt("OLD", json!({})).await.unwrap();
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        mare_binding::store::before_close_marker(move || {
            ready_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        let target = path.clone();
        let observer = std::thread::spawn(move || {
            ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let blocked = mare_store::SessionFile::open_existing(&target, None).is_err();
            release_tx.send(()).unwrap();
            blocked
        });
        exec(&h, "mare.ui.select = function() return 3 end; S:load(nil, TARGET)").await;
        assert!(observer.join().unwrap(), "the source lock was released before state installation");
        assert!(eval::<bool>(&h, "return S:info(nil).readonly == true").await);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        h.shutdown().await;
    })
    .await
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn readonly_source_change_during_old_close_poison_barrier() {
    local(async {
        use std::io::Write;
        use std::sync::mpsc;
        use std::time::Duration;
        let env = TestEnv::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = dunce::canonicalize(elsewhere.path()).unwrap();
        let path = env.write_session("readonly-publish-change.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let body = std::fs::read_to_string(&path).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&path, &body).unwrap();
        let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        h.prompt("OLD", json!({})).await.unwrap();
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        mare_binding::store::before_close_marker(move || {
            ready_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        let target = path.clone();
        let external = std::thread::spawn(move || {
            ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            writeln!(
                std::fs::OpenOptions::new().append(true).open(target).unwrap(),
                "{{\"type\":\"name\",\"name\":\"external\"}}"
            )
            .unwrap();
            release_tx.send(()).unwrap();
        });
        let (ok, err, switching): (bool, String, bool) = eval(
            &h,
            r#"
            mare.ui.select = function() return 3 end
            local ok, err = pcall(S.load, S, nil, TARGET)
            return ok, tostring(err), S:switching(nil)
        "#,
        )
        .await;
        external.join().unwrap();
        assert!(!ok && err.contains("changed") && switching, "{err}; switching={switching}");
        assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn readonly_choice_can_retire_reused_current_writer() {
    local(async {
        let env = TestEnv::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = dunce::canonicalize(elsewhere.path()).unwrap();
        let path = env.write_session(
            "readonly-reuse.jsonl",
            &[
                msg("m1", None, "user", "ORIGINAL"),
                msg("m2", Some("m1"), "assistant", "ANSWER"),
                json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
                msg("m3", Some("c1"), "user", "LATEST"),
            ],
        );
        let body = std::fs::read_to_string(&path).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&path, body).unwrap();
        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (ok, err, readonly, entries): (bool, String, bool, String) = eval(
            &h,
            r#"
            mare.ui.select = function() return 2 end
            S:load(nil, TARGET)
            mare.ui.select = function() return 3 end
            local ok, err = pcall(S.load, S, nil, TARGET)
            return ok, tostring(err), S:info(nil).readonly == true, mare.json.encode(S:entries(nil))
        "#,
        )
        .await;
        assert!(ok && readonly && entries.contains("ORIGINAL"), "{err}: {entries}");
        assert!(mare_store::SessionFile::open_existing(&path, None).is_ok());
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn readonly_choice_rejects_source_replacement_during_full_read() {
    local(async {
        for covers_leaf in [true, false] {
            let env = TestEnv::new().await;
            let elsewhere = tempfile::tempdir().unwrap();
            let other = dunce::canonicalize(elsewhere.path()).unwrap();
            let last = if covers_leaf { Some("c1") } else { Some("m1") };
            let path = env.write_session(
                "other-readonly-race.jsonl",
                &[
                    msg("m1", None, "user", "ORIGINAL"),
                    msg("m2", Some("m1"), "assistant", "ANSWER"),
                    json!({"type":"compaction", "id":"c1", "parent":"m2", "first_kept":"m2", "summary":"sum"}),
                    msg("m3", last, "user", "LATEST"),
                ],
            );
            let ix = mare_store::index::ready(&mare_shared::paths::sessions_dir()).unwrap();
            mare_store::index::reconcile(&ix).unwrap();
            let mut body = std::fs::read_to_string(&path).unwrap().replacen(
                &serde_json::to_string(&env.cwd).unwrap(),
                &serde_json::to_string(&other).unwrap(),
                1,
            );
            body.push_str(&json!({ "type": "name", "name": "index-ready" }).to_string());
            body.push('\n');
            std::fs::write(&path, &body).unwrap();
            let replacement = path.with_extension("replacement");
            std::fs::write(&replacement, body.replace("ORIGINAL", "FORGED")).unwrap();
            std::fs::create_dir_all(env.config_dir()).unwrap();
            std::fs::write(
                env.config_dir().join("init.lua"),
                concat!(
                    "mare._test_index_reconcile_done = false\n",
                    "local reconcile = mare.store.index_reconcile\n",
                    "mare.store.index_reconcile = function(...)\n",
                    "  local result = table.pack(reconcile(...))\n",
                    "  mare._test_index_reconcile_done = true\n",
                    "  return table.unpack(result, 1, result.n)\n",
                    "end\n"
                ),
            )
            .unwrap();
            let mut host = env.host();
            host.opts.load_init = true;
            host.opts.no_user_plugins = false;
            let h = host.build().await;
            expose(&h);
            fake_ui(&h).await;
            global(&h, "TARGET", path.to_string_lossy().to_string());
            global(&h, "REPLACEMENT", replacement.to_string_lossy().to_string());
            wait_until(5, "startup index reconcile", || async {
                eval::<bool>(&h, "return mare._test_index_reconcile_done == true").await
            })
            .await;
            let rows_before = index_rows();
            let ix = mare_store::index::ready(&mare_shared::paths::sessions_dir()).unwrap();
            let checkpoint_before = ix.lock().unwrap().checkpoint(&path).unwrap();
            let before: String = eval(&h, "return S:info(nil).id").await;
            let (ok, error, after, index_appends): (bool, String, String, i64) = eval(
                &h,
                r#"
                mare.ui.select = function() return 3 end
                INDEX_APPENDS = 0
                local append = mare.store.index_append
                mare.store.index_append = function(...)
                    INDEX_APPENDS = INDEX_APPENDS + 1
                    return append(...)
                end
                local read = mare.store.read_snapshot
                mare.store.read_snapshot = function(...)
                    mare.fs.rename(TARGET, TARGET .. '.moved')
                    mare.fs.rename(REPLACEMENT, TARGET)
                    return read(...)
                end
                local ok, err = pcall(S.load, S, nil, TARGET)
                mare.store.read_snapshot = read
                mare.store.index_append = append
                return ok, tostring(err), S:info(nil).id, INDEX_APPENDS
            "#,
            )
            .await;
            assert!(!ok && error.contains("changed"), "covers={covers_leaf}: {error}");
            assert_eq!(after, before);
            assert_eq!(index_appends, 0, "discarding the unactivated target must not append an index row");
            assert_eq!(index_rows(), rows_before, "discarding the unactivated target must not write the index");
            assert_eq!(ix.lock().unwrap().checkpoint(&path).unwrap(), checkpoint_before);
            h.shutdown().await;
        }
    })
    .await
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
                json!({"type":"session","version":2,"id":"dead0000-1111","cwd":"/w"}),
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
        wait_until(WAIT_SECS, "the notice", || {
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
        wait_until(WAIT_SECS, "the ambiguity", || {
            let h = h.clone();
            async move { notices(&h).await.contains("matches 2 sessions") }
        })
        .await;
        for (arg, want) in [("ALPHA", "abc11111-x"), ("abc2", "abc22222-y")] {
            exec(&h, &format!(r#"CM:run(nil, "/resume {arg}")"#)).await;
            let want = want.to_string();
            wait_until(WAIT_SECS, "the resume", || {
                let (h, want) = (h.clone(), want.clone());
                async move { eval::<String>(&h, "return S:info(nil).id").await == want }
            })
            .await;
        }
        h.shutdown().await;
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

#[tokio::test]
async fn unsupported_session_is_rejected_without_switching_or_modifying_it() {
    local(async {
        for ui in [false, true] {
            let env = TestEnv::new().await;
            let path = env.write_session("2026-01-01T00-00-00_future.jsonl", &[msg("m1", None, "user", "hello")]);
            let original = std::fs::read_to_string(&path).unwrap().replacen("\"version\":2", "\"version\":99", 1);
            assert!(original.contains("\"version\":99"));
            std::fs::write(&path, &original).unwrap();
            let mut backup = path.as_os_str().to_owned();
            backup.push(".v1.bak");
            std::fs::write(&backup, "keep backup").unwrap();
            let h = env.host().build().await;
            expose(&h);
            if ui {
                fake_ui(&h).await;
            }
            global(&h, "PATH", path.to_string_lossy().to_string());
            let (ok, err, before, after): (bool, String, String, String) = eval(
                &h,
                r#"
                local before = S:info(nil).id
                local ok, e = pcall(S.load, S, nil, PATH)
                return ok, tostring(e), before, S:info(nil).id
            "#,
            )
            .await;
            assert!(!ok && err.contains("unsupported session format version"), "{err}");
            assert_eq!(before, after);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            assert_eq!(std::fs::read_to_string(&backup).unwrap(), "keep backup");
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn rebuilding_index_skips_and_reports_unsupported_session_version() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        let path = env.write_session("2026-01-01T00-00-00_future.jsonl", &[msg("m1", None, "user", "hello")]);
        let body = std::fs::read_to_string(&path).unwrap().replacen("\"version\":2", "\"version\":99", 1);
        assert!(body.contains("\"version\":99"));
        std::fs::write(&path, &body).unwrap();
        let (ok, warnings): (bool, String) = eval(
            &h,
            r#"
            local ok = pcall(mare.store.index_rebuild)
            local _, _, warnings = mare.store.index_read({scope = "all", kind = "any", archived = "any"})
            return ok, table.concat(warnings or {}, "\n")
        "#,
        )
        .await;
        assert!(ok && warnings.contains("future.jsonl"), "{warnings}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn unsupported_session_warns_in_resume_and_can_be_deleted_by_path() {
    local(async {
        let env = TestEnv::new().await;
        let good = env.write_session("2026-01-01T00-00-00_good.jsonl", &[msg("m1", None, "user", "valid")]);
        let bad = env.write_session("2026-01-02T00-00-00_future.jsonl", &[msg("m2", None, "user", "future")]);
        let body = std::fs::read_to_string(&bad).unwrap().replacen("\"version\":2", "\"version\":99", 1);
        std::fs::write(&bad, &body).unwrap();

        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        global(&h, "BAD", bad.to_string_lossy().to_string());
        let listed: String = eval(&h, r#"return mare.json.encode(S:list(nil, false))"#).await;
        assert!(listed.contains("good.jsonl") && !listed.contains("future.jsonl"), "{listed}");
        let listed_notices = notices(&h).await;
        assert!(listed_notices.contains("future.jsonl"), "the plain list must warn");
        assert_eq!(listed_notices.matches("future.jsonl").count(), 1, "{listed_notices}");
        eval::<String>(&h, "return mare.json.encode(S:list(nil, false))").await;
        let repeated_list_notices = notices(&h).await;
        assert_eq!(repeated_list_notices.matches("future.jsonl").count(), 1, "{repeated_list_notices}");
        exec(
            &h,
            r#"RESUME_OPEN = false
               RESUME_CALLS = 0
               mare.ui.select = function(o)
                 local items = o.items or (o.tabs and o.tabs[o.tab or 1] and o.tabs[o.tab or 1].items) or {}
                 local labels = {}
                 local unsupported
                 for i, item in ipairs(items) do
                   if type(item) == 'table' then
                     labels[#labels + 1] = item.label .. ' ' .. (item.detail or '')
                     if item.disabled then unsupported = i end
                   else
                     labels[#labels + 1] = item
                   end
                 end
                 RESUME_ITEMS = table.concat(labels, '\n')
                 RESUME_DISABLED = unsupported ~= nil
                 RESUME_CALLS = RESUME_CALLS + 1
                 RESUME_OPEN = true
                 -- Even a host that returns a disabled row cannot resume it; it reopens the picker.
                 return RESUME_CALLS == 1 and unsupported or nil
               end
               CM:run(nil, "/resume")"#,
        )
        .await;
        wait_until(WAIT_SECS, "the /resume picker", || {
            let h = h.clone();
            async move { eval::<i64>(&h, "return RESUME_CALLS").await >= 2 }
        })
        .await;
        let (items, message, disabled, calls): (String, String, bool, i64) = eval(
            &h,
            "return RESUME_ITEMS, table.concat(N, '\\n'), RESUME_DISABLED, RESUME_CALLS",
        )
        .await;
        let bad_path = bad.to_string_lossy();
        let normalized = |path: &str| path.replace('\\', "/");
        assert!(items.contains("valid"), "the supported session remains listed: {items}");
        assert!(
            normalized(&items).contains(&normalized(bad_path.as_ref())),
            "the full unsupported path stays visible: {items} (expected {bad_path})"
        );
        assert!(items.contains("Version unsupported") && items.contains("/delete <path>"), "{items}");
        assert!(disabled, "the picker marked the unsupported path unselectable");
        assert!(calls >= 2, "returning the disabled item must reopen the picker: {calls}");
        assert!(message.contains("unsupported version") && message.contains("/delete <path>"), "{message}");
        assert_eq!(message.matches("future.jsonl").count(), 1, "the warning stays deduplicated in this Host: {message}");
        assert!(good.exists() && bad.exists(), "listing must leave session files intact");
        exec(&h, r#"CONFIRM_SEEN = false; mare.ui.confirm = function() CONFIRM_SEEN = true; return false end; CM:run(nil, "/delete " .. BAD)"#).await;
        wait_until(WAIT_SECS, "the delete confirmation", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return CONFIRM_SEEN").await }
        }).await;
        assert!(bad.exists(), "declining deletion must preserve the file");
        exec(&h, "mare.ui.confirm = function() return true end").await;
        exec(&h, r#"CM:run(nil, "/delete " .. BAD)"#).await;
        wait_until(WAIT_SECS, "delete unsupported session", || {
            let bad = bad.clone();
            async move { !bad.exists() }
        })
        .await;
        assert!(good.exists(), "the supported session remains");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn continue_skips_a_newer_unsupported_session() {
    local(async {
        let env = TestEnv::new().await;
        let good = env.write_session("2026-01-01T00-00-00_good.jsonl", &[msg("m1", None, "user", "valid")]);
        let bad = env.write_session("2026-01-02T00-00-00_future.jsonl", &[msg("m2", None, "user", "future")]);
        let body = std::fs::read_to_string(&bad).unwrap().replacen("\"version\":2", "\"version\":99", 1);
        std::fs::write(&bad, &body).unwrap();
        let h = env.host().resume().build().await;
        expose(&h);
        let resumed: String = eval(&h, "return S:info(nil).path").await;
        assert_eq!(std::path::Path::new(&resumed), good);
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), body);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cancelled_resume_keeps_the_old_session_writable_and_its_context() {
    local(async {
        let env = TestEnv::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = dunce::canonicalize(elsewhere.path()).unwrap();
        let target = env.write_session("cancel-u1.jsonl", &[msg("m1", None, "user", "TARGET-HISTORY")]);
        let target_body = std::fs::read_to_string(&target).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&target, &target_body).unwrap();
        let h = env.host().faux(json!([{ "text": "ORIGINAL-REPLY" }, { "text": "AFTER-CANCEL-REPLY" }])).build().await;
        expose(&h);
        h.prompt("ORIGINAL-PROMPT", json!({})).await.unwrap();
        let (old_id, old_path, old_messages): (String, String, String) =
            eval(&h, "return S:info(nil).id, S:info(nil).path, mare.json.encode(A:messages(nil))").await;
        global(&h, "TARGET", target.to_string_lossy().to_string());
        let finished: bool = eval(
            &h,
            r#"
            mare.ui.connected = function() return true end
            mare.ui.select = function() mare.task.sleep(500); return 1 end
            local ok = mare.task.timeout(50, function() S:load(nil, TARGET) end)
            return ok
        "#,
        )
        .await;
        assert!(!finished, "the load should time out before the cwd selection");
        let (after_id, after_path, messages): (String, String, String) =
            eval(&h, "return S:info(nil).id, S:info(nil).path, mare.json.encode(A:messages(nil))").await;
        assert_eq!((after_id, after_path, messages), (old_id, old_path.clone(), old_messages));
        let reply = h.prompt("AFTER-CANCEL-PROMPT", json!({})).await.unwrap();
        assert_eq!(reply["text"], "AFTER-CANCEL-REPLY", "{reply}");
        h.shutdown().await;
        let old_log = std::fs::read_to_string(old_path).unwrap();
        assert!(
            old_log.contains("ORIGINAL-PROMPT")
                && old_log.contains("AFTER-CANCEL-PROMPT")
                && old_log.contains("AFTER-CANCEL-REPLY"),
            "{old_log}"
        );
        assert_eq!(std::fs::read_to_string(target).unwrap(), target_body);
    })
    .await
}

#[tokio::test]
async fn u1_cancellation_closes_lua_scope_before_timeout_returns() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        let (finished, closed): (bool, bool) = eval(
            &h,
            r#"
            CLOSED = false
            local finished = mare.task.timeout(30, function()
                local scope <close> = setmetatable({}, { __close = function() CLOSED = true end })
                mare.task.sleep(1000)
            end)
            return finished, CLOSED
        "#,
        )
        .await;
        assert!(!finished && closed, "timeout must synchronously close a pending scope");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn u1_cancelled_select_and_task_close_lua_scopes() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        let (selected, after_select, after_abort): (i64, bool, bool) = eval(&h, r#"
            CLOSED_SELECT, CLOSED_TASK = false, false
            local selected = mare.task.select(
                function() local s <close> = setmetatable({}, {__close=function() CLOSED_SELECT=true end}); mare.task.sleep(1000) end,
                function() mare.task.sleep(30); return true end)
            mare.task.sleep(30)
            local after_select = CLOSED_SELECT
            local task = mare.task.spawn(function()
                local s <close> = setmetatable({}, {__close=function() CLOSED_TASK=true end}); mare.task.sleep(1000)
            end)
            mare.task.sleep(30)
            task:abort()
            pcall(task.wait, task)
            return selected, after_select, CLOSED_TASK
        "#).await;
        assert_eq!(selected, 2);
        assert!(after_select && after_abort, "cancelled tasks must close scopes");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn prompt_during_interactive_resume_is_rejected_and_can_be_retried() {
    local(async {
        let env = TestEnv::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = dunce::canonicalize(elsewhere.path()).unwrap();
        let path = env.write_session("transaction-probe.jsonl", &[msg("m1", None, "user", "old-history")]);
        let body = std::fs::read_to_string(&path).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&path, body).unwrap();
        let h = env.host().faux(json!([{ "text": "DURING-LOAD-REPLY" }])).build().await;
        expose(&h);
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(
            &h,
            r#"SELECT_WAITING = false
            mare.ui.connected = function() return true end
            mare.ui.select = function() SELECT_WAITING = true; mare.task.sleep(350); return 1 end"#,
        )
        .await;
        let loader = h.clone();
        let loading = tokio::task::spawn_local(async move {
            eval::<(bool, String)>(
                &loader,
                r#"local ok, err = pcall(S.load, S, nil, TARGET); return ok, tostring(err)"#,
            )
            .await
        });
        wait_until(5, "interactive session selection", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return SELECT_WAITING").await }
        })
        .await;
        let reply = h.prompt("DURING-LOAD-PROMPT", json!({})).await.unwrap();
        let (other_switch, switch_error): (bool, String) =
            eval(&h, "local ok, err = pcall(S.new, S, nil); return ok, tostring(err)").await;
        assert!(!other_switch && switch_error.contains("switch") && switch_error.contains("retry"), "{switch_error}");
        let continuing: String = eval(&h, "return mare.json.encode(A:continue(nil))").await;
        let continuing: serde_json::Value = serde_json::from_str(&continuing).unwrap();
        let (loaded, why) = loading.await.unwrap();
        let active: String = eval(&h, "return mare.json.encode(A:messages())").await;
        let retried = h.prompt("AFTER-LOAD-PROMPT", json!({})).await.unwrap();
        h.shutdown().await;
        let text = std::fs::read_to_string(path).unwrap();
        assert!(loaded, "load failed: {why}");
        assert!(reply["error"].as_str().is_some_and(|e| e.contains("switch") && e.contains("retry")), "{reply}");
        assert!(
            continuing["error"].as_str().is_some_and(|e| e.contains("switch") && e.contains("retry")),
            "{continuing}"
        );
        assert!(!active.contains("DURING-LOAD-PROMPT") && !text.contains("DURING-LOAD-PROMPT"), "{active} / {text}");
        assert!(
            retried.get("error").is_none() && text.contains("AFTER-LOAD-PROMPT") && text.contains("DURING-LOAD-REPLY"),
            "{retried} / {text}"
        );
    })
    .await
}

#[tokio::test]
async fn notification_wake_waits_until_session_resume_finishes() {
    local(async {
        let env = TestEnv::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = dunce::canonicalize(elsewhere.path()).unwrap();
        let path = env.write_session("wake-transaction.jsonl", &[msg("m1", None, "user", "old-history")]);
        let body = std::fs::read_to_string(&path).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&path, body).unwrap();
        let h = env.host().faux(json!([{ "text": "WAKE-REPLY" }])).build().await;
        expose(&h);
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(
            &h,
            r#"SELECT_WAITING = false
            mare.ui.connected = function() return true end
            mare.ui.select = function() SELECT_WAITING = true; mare.task.sleep(350); return 1 end"#,
        )
        .await;
        let loader = h.clone();
        let loading = tokio::task::spawn_local(async move {
            eval::<bool>(&loader, "local ok = pcall(S.load, S, nil, TARGET); return ok").await
        });
        wait_until(5, "interactive session selection", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return SELECT_WAITING").await }
        })
        .await;
        exec(&h, r#"A:notify(nil, "DEFERRED-NOTE", {wake=true})"#).await;
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let busy: bool = eval(&h, "return A:busy(nil)").await;
        assert!(!busy, "notification must not start a turn during a switch");
        assert!(loading.await.unwrap());
        wait_until(5, "deferred notification", || {
            let h = h.clone();
            async move { eval::<String>(&h, "return mare.json.encode(A:messages())").await.contains("WAKE-REPLY") }
        })
        .await;
        h.shutdown().await;
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("DEFERRED-NOTE") && text.contains("WAKE-REPLY"), "{text}");
    })
    .await
}

#[tokio::test]
async fn cancelling_during_target_read_releases_its_handle_and_keeps_old_writer() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("target-read.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let h = env.host().faux(json!([{ "text": "SEED" }, { "text": "RETRY" }])).build().await;
        expose(&h);
        h.prompt("OLD", json!({})).await.unwrap();
        let (old_id, old_path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (finished, switching, opened, err): (bool, bool, bool, String) = eval(
            &h,
            r#"
            local original = mare.store.read_tail_snapshot
            mare.store.read_tail_snapshot = function(...) mare.task.sleep(500); return original(...) end
            local finished = mare.task.timeout(40, function() S:load(nil, TARGET) end)
            mare.store.read_tail_snapshot = original
            local ok, f = pcall(mare.store.open, TARGET, {existing=true, defer_activation=true})
            if ok then f:close() end
            return finished, S:switching(nil), ok, tostring(f)
        "#,
        )
        .await;
        assert!(!finished && !switching && opened, "finished={finished} switching={switching} opened={opened} {err}");
        let (id, current): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
        assert_eq!((id, current), (old_id, old_path.clone()));
        assert_eq!(h.prompt("RETRY-PROMPT", json!({})).await.unwrap()["text"], "RETRY");
        h.shutdown().await;
        assert!(std::fs::read_to_string(old_path).unwrap().contains("RETRY-PROMPT"));
    })
    .await
}

#[tokio::test]
async fn cancellation_after_publication_finishes_events_and_keeps_new_session() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("committed.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let h = env.host().faux(json!([{ "text": "AFTER-COMMIT" }])).build().await;
        expose(&h);
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            CHANGED_COUNT, LOADED_COUNT, CHANGED_WAITING = 0, 0, false
            CHANGED_TX, CHANGED_RX = mare.task.channel()
            RELEASE_TX, RELEASE_RX = mare.task.channel()
            C:on("session/changed", function(e)
                if e.reason == "resume" then
                    CHANGED_COUNT = CHANGED_COUNT + 1
                    CHANGED_WAITING = true
                    CHANGED_TX:send(true)
                    RELEASE_RX:recv()
                end
            end)
            C:on("session/loaded", function() LOADED_COUNT = LOADED_COUNT + 1 end)
        "#,
        )
        .await;
        let (finished, waiting, switching, active): (bool, bool, bool, String) = eval(
            &h,
            r#"
            local load = mare.task.spawn(function() S:load(nil, TARGET) end)
            local ready = mare.task.timeout(2000, function() CHANGED_RX:recv() end)
            if not ready then
                RELEASE_TX:send(true)
                load:abort()
                pcall(load.wait, load)
                return false, CHANGED_WAITING, S:switching(nil), S:info(nil).path
            end
            local finished = load:done()
            load:abort()
            pcall(load.wait, load)
            local waiting, switching, active = CHANGED_WAITING, S:switching(nil), S:info(nil).path
            RELEASE_TX:send(true)
            return finished, waiting, switching, active
        "#,
        )
        .await;
        assert!(!finished && waiting && switching, "finished={finished} waiting={waiting} switching={switching}");
        assert_eq!(active, path.to_string_lossy());
        let blocked = h.prompt("TOO-EARLY", json!({})).await.unwrap();
        assert!(blocked["error"].as_str().is_some_and(|e| e.contains("switch")), "{blocked}");
        wait_until(5, "post-commit notifications", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return not S:switching(nil) and LOADED_COUNT == 1").await }
        })
        .await;
        let (changed, loaded): (i64, i64) = eval(&h, "return CHANGED_COUNT, LOADED_COUNT").await;
        assert_eq!((changed, loaded), (1, 1));
        assert_eq!(h.prompt("AFTER", json!({})).await.unwrap()["text"], "AFTER-COMMIT");
        h.shutdown().await;
        let log = std::fs::read_to_string(path).unwrap();
        assert!(log.contains("AFTER") && !log.contains("TOO-EARLY"), "{log}");
    })
    .await
}

#[tokio::test]
async fn locked_sources_offer_fork_and_damaged_sources_hide_it() {
    local(async {
        for (locked, damaged) in [(true, false), (false, true), (true, true)] {
            let env = TestEnv::new().await;
            let path = env.write_durable_session(
                "fork-source.jsonl",
                &[
                    msg("m1", None, "user", "INTACT-PREFIX"),
                    msg("m2", Some("m1"), "assistant", "LATER-RECORD"),
                    run_end("m2"),
                ],
            );
            let mut original = std::fs::read_to_string(&path).unwrap();
            if damaged {
                let offset = original.lines().take(2).map(|line| line.len() + 1).sum();
                original.insert_str(offset, "invalid json\n");
                std::fs::write(&path, &original).unwrap();
            }
            let lock = if locked {
                let f = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(mare_store::lock_path(&path))
                    .unwrap();
                f.try_lock().unwrap();
                Some(f)
            } else {
                None
            };
            let h = env.host().build().await;
            expose(&h);
            fake_ui(&h).await;
            global(&h, "TARGET", path.to_string_lossy().to_string());
            global(&h, "DAMAGED", damaged);
            let (ok, err, fork_path, damaged_path, items, readonly, fork_ok, fork_err): (
                bool,
                String,
                String,
                String,
                String,
                bool,
                bool,
                String,
            ) = eval(
                &h,
                r#"
                DAMAGED_PATH = ''
                C:on('session/damaged', function(e) DAMAGED_PATH = e.path or '' end)
                mare.ui.select = function(opts)
                    MENU_ITEMS = {}
                    for _, item in ipairs(opts.items) do MENU_ITEMS[#MENU_ITEMS + 1] = item.label end
                    return 1
                end
                local ok, err = pcall(S.load, S, nil, TARGET)
                local fork_ok, fork_err = true, ''
                if DAMAGED then fork_ok, fork_err = pcall(S.fork, S, nil, nil, true) end
                local info = S:info(nil)
                return ok, tostring(err), info.path or '', DAMAGED_PATH,
                    table.concat(MENU_ITEMS, ', '), info.readonly == true, fork_ok, tostring(fork_err)
            "#,
            )
            .await;
            if damaged {
                assert!(ok, "{err}");
                assert_eq!(items, "View read-only");
                assert!(readonly);
                assert_eq!(fork_path, path.to_string_lossy());
                assert!(!fork_ok && fork_err.contains("damaged"), "{fork_err}");
                assert_eq!(damaged_path, path.to_string_lossy());
            } else {
                assert!(ok, "{err}");
                assert_eq!(items, "Fork into a new session, View read-only");
                assert!(!readonly);
                assert_ne!(fork_path, path.to_string_lossy());
                assert!(fork_ok, "{fork_err}");
                assert!(damaged_path.is_empty());
            }
            h.shutdown().await;
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            drop(lock);
        }
    })
    .await
}

#[tokio::test]
async fn yielding_agent_publication_is_refused_before_session_handover() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("yield-agent.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let h = env.host().faux(json!([{ "text": "OLD" }, { "text": "AFTER" }])).build().await;
        expose(&h);
        h.prompt("OLD-PROMPT", json!({})).await.unwrap();
        let (id, old_path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (ok, err, still_id, switching): (bool, String, String, bool) = eval(
            &h,
            r#"
            local original = A.adopt_session
            A.adopt_session = function() mare.task.sleep(1000) end
            local ok, err = pcall(S.load, S, nil, TARGET)
            A.adopt_session = original
            return ok, tostring(err), S:info(nil).id, S:switching(nil)
        "#,
        )
        .await;
        assert!(!ok && err.contains("yielded") && switching, "{err}");
        assert_eq!(still_id, id);
        assert!(h.prompt("NEXT", json!({})).await.is_err());
        h.shutdown().await;
        assert!(!std::fs::read_to_string(old_path).unwrap().contains("NEXT"));
    })
    .await
}

#[tokio::test]
async fn request_recovery_failure_still_delivers_commit_events() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "recover-failure.jsonl",
            &[
                msg("m1", None, "user", "TARGET"),
                json!({"type":"custom", "kind":"agent/request", "data":{"request_id":"r1", "attempt":0}}),
            ],
        );
        let h = env.host().build().await;
        expose(&h);
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (ok, err, active, switching, changed, loaded): (bool, String, String, bool, i64, i64) = eval(
            &h,
            r#"
            CHANGED, LOADED = 0, 0
            C:on("session/changed", function(e) if e.reason == "resume" then CHANGED = CHANGED + 1 end end)
            C:on("session/loaded", function() LOADED = LOADED + 1 end)
            local original = A.set_pending_request
            A.set_pending_request = function() error("injected recovery failure") end
            local ok, err = pcall(S.load, S, nil, TARGET)
            A.set_pending_request = original
            return ok, tostring(err), S:info(nil).path, S:switching(nil), CHANGED, LOADED
        "#,
        )
        .await;
        assert!(!ok && err.contains("session committed") && err.contains("injected recovery failure"), "{err}");
        assert_eq!(active, path.to_string_lossy());
        assert!(switching, "recovery failure keeps the host blocked");
        assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
        assert_eq!((changed, loaded), (1, 1));
        h.shutdown().await;
    })
    .await
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn failed_request_recovery_journal_write_poison_barrier_blocks_turns() {
    local(async {
        for event in ["agent/request-aborted", "agent/request"] {
            let env = TestEnv::new().await;
            let path = env.write_session(
                "recover-write-failure.jsonl",
                &[
                    msg("m1", None, "user", "TARGET"),
                    json!({"type":"custom", "kind":"agent/request", "data":{"request_id":"r1", "attempt":0}}),
                ],
            );
            let h = env.host().build().await;
            expose(&h);
            global(&h, "TARGET", path.to_string_lossy().to_string());
            global(&h, "FAIL_EVENT", event);
            let fail = h
                .lua()
                .create_function(|lua, ()| {
                    mare_binding::exec_gate::fail_session_journal_ops(lua, 0, true, false);
                    Ok(())
                })
                .unwrap();
            global(&h, "FAIL_NEXT_APPEND", fail);
            let (ok, error, switching, changed, loaded): (bool, String, bool, i64, i64) = eval(
                &h,
                r#"
                local changed, loaded = 0, 0
                C:on('session/changed', function(e) if e.reason == 'resume' then changed = changed + 1 end end)
                C:on('session/loaded', function() loaded = loaded + 1 end)
                C:on(FAIL_EVENT, function() FAIL_NEXT_APPEND() end, {priority=1000, once=true})
                local ok, err = pcall(S.load, S, nil, TARGET)
                return ok, tostring(err), S:switching(nil), changed, loaded
            "#,
            )
            .await;
            assert!(!ok && error.contains("injected journal append failure") && switching, "{event}: {error}");
            assert_eq!((changed, loaded), (1, 1));
            assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
            let after = std::fs::read(&path).unwrap();
            h.shutdown().await;
            assert_eq!(std::fs::read(&path).unwrap(), after);
        }
    })
    .await
}

#[tokio::test]
async fn cancelling_resume_picker_or_directory_choice_keeps_current_session() {
    local(async {
        for locked in [false, true] {
            let env = TestEnv::new().await;
            let elsewhere = tempfile::tempdir().unwrap();
            let other = dunce::canonicalize(elsewhere.path()).unwrap();
            let path = env.write_session("dismissed.jsonl", &[msg("m1", None, "user", "TARGET")]);
            let body = std::fs::read_to_string(&path).unwrap().replacen(
                &serde_json::to_string(&env.cwd).unwrap(),
                &serde_json::to_string(&other).unwrap(),
                1,
            );
            std::fs::write(&path, &body).unwrap();
            let lock = if locked {
                let f = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(mare_store::lock_path(&path))
                    .unwrap();
                f.try_lock().unwrap();
                Some(f)
            } else {
                None
            };
            let h = env.host().faux(json!([{ "text": "SEED" }, { "text": "CONTINUED" }])).build().await;
            expose(&h);
            h.prompt("BEFORE", json!({})).await.unwrap();
            let (id, old_path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
            global(&h, "TARGET", path.to_string_lossy().to_string());
            let (ok, err, after, switching): (bool, String, String, bool) = eval(
                &h,
                r#"
                mare.ui.connected = function() return true end
                mare.ui.select = function() return nil end
                local ok, err = pcall(S.load, S, nil, TARGET)
                return ok, tostring(err), S:info(nil).id, S:switching(nil)
            "#,
            )
            .await;
            assert!(!ok && err.contains("cancelled") && !switching, "locked={locked}: {err}");
            assert_eq!(after, id);
            assert_eq!(h.prompt("AFTER", json!({})).await.unwrap()["text"], "CONTINUED");
            h.shutdown().await;
            assert!(std::fs::read_to_string(old_path).unwrap().contains("AFTER"));
            assert_eq!(std::fs::read_to_string(path).unwrap(), body);
            drop(lock);
        }
    })
    .await
}

#[tokio::test]
async fn select_cancellation_releases_target_before_returning() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("select-target.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let h = env.host().build().await;
        expose(&h);
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (selected, switching, opened, err): (i64, bool, bool, String) = eval(
            &h,
            r#"
            local read = mare.store.read_tail_snapshot
            mare.store.read_tail_snapshot = function(...) mare.task.sleep(500); return read(...) end
            local selected = mare.task.select(
                function() S:load(nil, TARGET) end,
                function() mare.task.sleep(40); return true end)
            mare.store.read_tail_snapshot = read
            local ok, file = pcall(mare.store.open, TARGET, {existing=true, defer_activation=true})
            if ok then file:close() end
            return selected, S:switching(nil), ok, tostring(file)
        "#,
        )
        .await;
        assert_eq!(selected, 2);
        assert!(!switching && opened, "switching={switching}, opened={opened}, {err}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cancelling_an_outer_select_cannot_leave_a_background_session_switch() {
    local(async {
        let env = TestEnv::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = dunce::canonicalize(elsewhere.path()).unwrap();
        let path = env.write_session("nested-select.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let body = std::fs::read_to_string(&path).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&path, &body).unwrap();
        let h = env.host().faux(json!([{ "text": "SEED" }, { "text": "AFTER" }])).build().await;
        expose(&h);
        h.prompt("BEFORE", json!({})).await.unwrap();
        let (id, old_path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (finished, after, switching): (bool, String, bool) = eval(
            &h,
            r#"
            mare.ui.connected = function() return true end
            mare.ui.select = function() mare.task.sleep(180); return 1 end
            local finished = mare.task.timeout(40, function()
                return mare.task.select(function() return S:load(nil, TARGET) end, function() mare.task.sleep(1000) end)
            end)
            mare.task.sleep(250)
            return finished, S:info(nil).id, S:switching(nil)
        "#,
        )
        .await;
        assert!(!finished && !switching);
        assert_eq!(after, id, "cancelled outer select must not commit later");
        assert_eq!(h.prompt("AFTER", json!({})).await.unwrap()["text"], "AFTER");
        h.shutdown().await;
        assert!(std::fs::read_to_string(old_path).unwrap().contains("AFTER"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), body);
    })
    .await
}

#[tokio::test]
async fn malformed_queued_inputs_cannot_partially_adopt_a_session() {
    for queue in [
        json!({"steer":42}),
        json!({"follow":["legacy text"]}),
        json!({"follow":[{"text":"missing identity"}]}),
        json!({"follow":[{"id":"same","text":"one"},{"id":"same","text":"two"}]}),
    ] {
        local(async {
            let env = TestEnv::new().await;
            let target = env.write_session(
                "bad-queue.jsonl",
                &[msg("m1", None, "user", "TARGET"), json!({"type":"custom", "kind":"agent/queue", "data":queue})],
            );
            let body = std::fs::read_to_string(&target).unwrap();
            let h = env.host().faux(json!([{ "text": "OLD" }, { "text": "AFTER" }])).build().await;
            expose(&h);
            h.prompt("ORIGINAL", json!({})).await.unwrap();
            let (id, before): (String, String) =
                eval(&h, "return S:info(nil).id, mare.json.encode(A:messages(nil))").await;
            global(&h, "TARGET", target.to_string_lossy().to_string());
            let (ok, err, after_id, after): (bool, String, String, String) = eval(
                &h,
                r#"
            local ok, e = pcall(S.load, S, nil, TARGET)
            return ok, tostring(e), S:info(nil).id, mare.json.encode(A:messages(nil))
        "#,
            )
            .await;
            assert!(!ok, "malformed queue unexpectedly accepted: {err}");
            assert_eq!((after_id, after), (id, before), "failed adoption changed live state: {err}");
            assert_eq!(h.prompt("NEXT", json!({})).await.unwrap()["text"], "AFTER");
            h.shutdown().await;
            assert_eq!(std::fs::read_to_string(target).unwrap(), body);
        })
        .await;
    }
}

#[tokio::test]
async fn cancelled_resume_does_not_print_preparation_warnings() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("warning-cancel.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let body = std::fs::read_to_string(&path).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            "\"/definitely/not/a/mare/directory\"",
            1,
        );
        std::fs::write(&path, body).unwrap();
        let h = env.host().build().await;
        expose(&h);
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (finished, printed): (bool, String) = eval(
            &h,
            r#"
            local original_tail, original_read, stderr = mare.store.read_tail_snapshot, mare.store.read_snapshot, io.stderr
            local printed = ''
            io.stderr = { write = function(_, text) printed = printed .. text end }
            mare.store.read_tail_snapshot = function(p)
                local tail = original_tail(p)
                tail.partial = true
                tail.entries = {{type='message', id='leaf', parent='missing', message={role='user',content={}}}}
                return tail
            end
            mare.store.read_snapshot = function(...) mare.task.sleep(500); return original_read(...) end
            local finished = mare.task.timeout(50, function() S:load(nil, TARGET) end)
            io.stderr, mare.store.read_snapshot, mare.store.read_tail_snapshot = stderr, original_read, original_tail
            return finished, printed
        "#,
        )
        .await;
        assert!(!finished, "load should be cancelled while reading full history");
        assert!(printed.is_empty(), "preparation warning escaped from a cancelled switch: {printed}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn locked_fork_keeps_the_selected_working_directory() {
    local(async {
        let env = TestEnv::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let other = dunce::canonicalize(elsewhere.path()).unwrap();
        let target = env.write_session(
            "locked-other-cwd.jsonl",
            &[
                msg("m1", None, "user", "TARGET"),
                json!({"type":"custom", "kind":"working-directory/change", "data":{"to":other}}),
                msg("m2", Some("m1"), "assistant", "DONE"),
                run_end("m2"),
            ],
        );
        let body = std::fs::read_to_string(&target).unwrap().replacen(
            &serde_json::to_string(&env.cwd).unwrap(),
            &serde_json::to_string(&other).unwrap(),
            1,
        );
        std::fs::write(&target, &body).unwrap();
        drop(mare_store::SessionFile::open_existing(&target, None).unwrap());
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(mare_store::lock_path(&target))
            .unwrap();
        lock.try_lock().unwrap();
        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", target.to_string_lossy().to_string());
        let (ok, error, fork_path, loaded_cwd): (bool, String, String, String) = eval(
            &h,
            r#"
            LOADED_CWD = ''
            C:on('session/loaded', function(e) LOADED_CWD = e.shell_cwd or '' end)
            mare.ui.select = function() return 1 end
            local ok, err = pcall(S.load, S, nil, TARGET)
            return ok, tostring(err), S:info(nil).path or '', LOADED_CWD
        "#,
        )
        .await;
        assert!(ok, "{error}");
        assert_ne!(fork_path, target.to_string_lossy());
        assert_eq!(loaded_cwd, other.to_string_lossy());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), body);
        drop(lock);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn completion_notification_failure_still_delivers_commit_events() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "completion-notification-error.jsonl",
            &[
                msg("m1", None, "user", "TARGET"),
                json!({"type":"custom", "kind":"agent/queue", "data":{"follow":[{"id":"queued-id","text":"queued"}]}}),
            ],
        );
        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (ok, err, active, switching, events): (bool, String, String, bool, String) = eval(
            &h,
            r#"
            EVENTS = {}
            C:on('agent/messages-replaced', function() EVENTS[#EVENTS + 1] = 'messages' end)
            C:on('session/changed', function(e) if e.reason == 'resume' then EVENTS[#EVENTS + 1] = 'changed' end end)
            C:on('session/loaded', function() EVENTS[#EVENTS + 1] = 'loaded' end)
            local notify = mare.ui.notify
            mare.ui.notify = function() error('injected notification failure') end
            local ok, err = pcall(S.load, S, nil, TARGET)
            mare.ui.notify = notify
            return ok, tostring(err), S:info(nil).path, S:switching(nil), table.concat(EVENTS, ',')
        "#,
        )
        .await;
        assert!(!ok && err.contains("session committed") && err.contains("injected notification failure"), "{err}");
        assert_eq!(active, path.to_string_lossy());
        assert!(!switching);
        assert_eq!(events, "messages,changed,loaded");
        assert_eq!(eval::<String>(&h, "return A:queued(nil).follow[1].text").await, "queued");
        h.shutdown().await;
    })
    .await
}

async fn assert_partial_adoption_poisoned(mode: &str) {
    let env = TestEnv::new().await;
    let path = env.write_session("agent-partial-adoption.jsonl", &[msg("m1", None, "user", "TARGET")]);
    let probe = env.write_session("agent-write-probe.jsonl", &[msg("p1", None, "user", "PROBE")]);
    let target_before = std::fs::read(&path).unwrap();
    let probe_before = std::fs::read(&probe).unwrap();
    let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
    expose(&h);
    exec(
        &h,
        r#"
        TURN_STARTED = false
        C:on('agent/turn-start', function() TURN_STARTED = true end, {priority=math.maxinteger})
    "#,
    )
    .await;
    h.prompt("BEFORE", json!({})).await.unwrap();
    assert!(
        eval::<bool>(&h, "return TURN_STARTED").await,
        "positive control: agent/turn-start must fire on a healthy turn"
    );
    let old_path: String = eval(&h, "return S:info(nil).path").await;
    let old_before = std::fs::read(&old_path).unwrap();
    global(&h, "TARGET", path.to_string_lossy().to_string());
    global(&h, "PROBE", probe.to_string_lossy().to_string());
    global(&h, "ADOPTION_FAILURE", mode);
    let (ok, err, session_before, session_after, agent_before, agent_after, messages_before, messages_after): (
        bool,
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
        J = mare.store.open(PROBE, {existing=true, auxiliary=true})
        local session_before, agent_before = S:info(nil).id, A:state(nil).session_id
        local messages_before = mare.json.encode(A:messages(nil))
        local original = A.adopt_session
        A.adopt_session = function(self, caller, snapshot)
            A:set_session_id(nil, snapshot.id)
            A:set_messages(nil, snapshot.messages)
            if ADOPTION_FAILURE == 'yield' then mare.task.sleep(100) end
            if ADOPTION_FAILURE == 'nil' then return nil, 'injected adoption failure' end
            if ADOPTION_FAILURE == 'false' then return false, 'injected adoption failure' end
            error('injected adoption failure')
        end
        local ok, err = pcall(S.load, S, nil, TARGET)
        A.adopt_session = original
        return ok, tostring(err), session_before, S:info(nil).id,
            agent_before, A:state(nil).session_id, messages_before, mare.json.encode(A:messages(nil))
    "#,
    )
    .await;
    assert!(!ok, "{err}");
    assert_eq!(session_after, session_before, "{err}");
    assert_ne!(agent_after, agent_before, "the defective provider really changed agent identity");
    assert_ne!(messages_after, messages_before, "the defective provider really changed context");
    let (entries_before, records_before): (String, String) =
        eval(&h, "return mare.json.encode(S:entries(nil)), mare.json.encode(S:records(nil))").await;
    let (switching, prompt_err, lease_err, exec_ok, append_ok, open_ok, http_ok, record_ok, proxy_ok, event_error):
        (bool, String, String, bool, bool, bool, bool, bool, bool, String) = eval(&h, r#"
        INPUT_ESCAPED = false
        TURN_STARTED = false
        C:on('input/submit', function() INPUT_ESCAPED = true end, {priority=math.maxinteger})
        C:on('frontend/prompt', function() error('blocked event was dispatched') end, {priority=math.maxinteger})
        local proxy = C:inject('agent')
        local prompt_method, mt = A.prompt, getmetatable(A)
        local looked_up = false
        A.prompt = nil
        setmetatable(A, {__index=function() looked_up = true; return prompt_method end})
        local proxy_ok = pcall(function() return proxy:prompt('must not run') end)
        setmetatable(A, mt)
        A.prompt = prompt_method
        assert(not looked_up, 'blocked proxy lookup reached provider')
        local event = C:bail('frontend/prompt', {text='must not run'})
        local prompt = A:prompt(nil, 'must not run')
        local lease, lease_err = mare.request_lease()
        local exec_ok = pcall(mare.exec.run, {call_id='bad'}, function() error('executed') end)
        local append_ok = pcall(J.append, J, {type='custom', kind='bad'})
        local open_ok = pcall(mare.store.open, PROBE, {existing=true, auxiliary=true})
        local http_ok = pcall(mare.http.request, {url='http://127.0.0.1:1'})
        local record_ok = S:record(nil, 'bad', {})
        return S:switching(nil), tostring(prompt.error), tostring(lease_err), exec_ok, append_ok, open_ok, http_ok, record_ok == true, proxy_ok, tostring(event and event.error)
    "#).await;
    assert!(switching && prompt_err.contains("restart") && lease_err.contains("restart"), "{prompt_err}; {lease_err}");
    assert!(!exec_ok && !append_ok && !open_ok && !http_ok && !record_ok && !proxy_ok);
    assert!(event_error.contains("restart"), "{event_error}");
    let (checkpoint_ok, diagnostics_ok): (bool, bool) = eval(
        &h,
        r#"
        local checkpoint_ok = pcall(J.checkpoint, J)
        local rows, total = mare.store.index_read({scope='all', kind='any', archived='any'})
        return checkpoint_ok, type(rows) == 'table' and type(total) == 'number'
    "#,
    )
    .await;
    assert!(!checkpoint_ok && diagnostics_ok);
    let (result, reason, unchanged): (bool, String, bool) = eval(
        &h,
        r#"
        local before = mare.json.encode(mare.proc.sandbox.current())
        local result, reason = S:set_sandbox_mode(nil, 'read-only')
        return result ~= nil, tostring(reason), mare.json.encode(mare.proc.sandbox.current()) == before
    "#,
    )
    .await;
    assert!(!result && reason.contains("restart") && unchanged, "{reason}");
    h.submit("MUST-NOT-RUN").await;
    assert!(!eval::<bool>(&h, "return INPUT_ESCAPED").await);
    assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
    assert!(h.continue_turn().await.is_err());
    assert_eq!(eval::<String>(&h, "return mare.json.encode(A:messages(nil))").await, messages_after);
    assert!(!eval::<bool>(&h, "return A:busy(nil)").await);
    assert!(!eval::<bool>(&h, "return TURN_STARTED").await);
    let (entries_after, records_after): (String, String) =
        eval(&h, "return mare.json.encode(S:entries(nil)), mare.json.encode(S:records(nil))").await;
    assert_eq!(entries_after, entries_before);
    assert_eq!(records_after, records_before);
    assert_eq!(std::fs::read(&old_path).unwrap(), old_before);
    assert_eq!(std::fs::read(&path).unwrap(), target_before);
    assert_eq!(std::fs::read(&probe).unwrap(), probe_before);
    exec(&h, "J:close()").await;
    h.shutdown().await;
    let fresh = env.host().faux(json!([{ "text": "RECOVERED" }])).build().await;
    assert_eq!(fresh.prompt("AFTER-RESTART", json!({})).await.unwrap()["text"], "RECOVERED");
    fresh.shutdown().await;
}

#[tokio::test]
async fn failing_agent_adoption_poison_barrier_contains_mixed_context() {
    local(assert_partial_adoption_poisoned("throw")).await
}

#[tokio::test]
async fn yielding_agent_adoption_poison_barrier_contains_mixed_context() {
    local(assert_partial_adoption_poisoned("yield")).await
}

#[tokio::test]
async fn reported_agent_adoption_failure_poison_barrier_contains_mixed_context() {
    local(async {
        assert_partial_adoption_poisoned("nil").await;
        assert_partial_adoption_poisoned("false").await;
    })
    .await
}

#[tokio::test]
async fn reported_agent_revision_errors_poison_before_publication() {
    local(async {
        for method in ["session_revision", "check_session_revision"] {
            for mode in ["nil", "false"] {
                let env = TestEnv::new().await;
                let path = env.write_session("revision-error.jsonl", &[msg("m1", None, "user", "TARGET")]);
                let before = std::fs::read(&path).unwrap();
                let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
                expose(&h);
                h.prompt("BEFORE", json!({})).await.unwrap();
                global(&h, "TARGET", path.to_string_lossy().to_string());
                global(&h, "METHOD", method);
                global(&h, "MODE", mode);
                let (ok, error, switching): (bool, String, bool) = eval(
                    &h,
                    r#"
                    local original = A[METHOD]
                    A[METHOD] = function()
                        if MODE == 'nil' then return nil, 'revision refused' end
                        return false, 'revision refused'
                    end
                    local ok, err = pcall(S.load, S, nil, TARGET)
                    A[METHOD] = original
                    return ok, tostring(err), S:switching(nil)
                "#,
                )
                .await;
                assert!(!ok && error.contains("revision refused") && switching, "{method}/{mode}: {error}");
                assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
                h.shutdown().await;
                assert_eq!(std::fs::read(&path).unwrap(), before);
            }
        }
    })
    .await
}

#[tokio::test]
async fn cached_raw_replacement_agent_does_not_bypass_poison() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        let calls: i64 = eval(
            &h,
            r#"
            local calls = 0
            local replacement = setmetatable({}, {__index=A})
            for _, method in ipairs({'prompt', 'continue', 'steer'}) do
                replacement[method] = function(self) assert(self == replacement); calls = calls + 1 end
            end
            C:provide('agent', replacement)
            local raw = C:service('agent')
            assert(rawequal(raw, C:service('agent')))
            local prompt, continue, steer = raw.prompt, raw.continue, raw.steer
            prompt(raw, nil, 'BEFORE')
            calls = 0
            mare.task.fail_session('injected failure')
            pcall(prompt, raw, nil, 'MUST-NOT-RUN')
            pcall(continue, raw, nil)
            pcall(steer, raw, nil, 'MUST-NOT-RUN')
            assert(not pcall(function() return raw.prompt end))
            return calls
        "#,
        )
        .await;
        assert_eq!(calls, 0, "raw provider bypassed host poison");
        h.shutdown().await;
    })
    .await
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn completion_spawn_failure_poison_barrier_blocks_new_work() {
    local(async {
      for after_registration in [false, true] {
        let env = TestEnv::new().await;
        let path = env.write_session("completion-spawn-failure.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let original = std::fs::read(&path).unwrap();
        let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
        expose(&h);
        h.prompt("BEFORE", json!({})).await.unwrap();
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(&h, r#"
            EVENTS = {}
            C:on('agent/messages-replaced', function() EVENTS[#EVENTS + 1] = 'messages' end)
            C:on('session/changed', function(e) if e.reason == 'resume' then EVENTS[#EVENTS + 1] = 'changed' end end)
            C:on('session/loaded', function() EVENTS[#EVENTS + 1] = 'loaded' end)
        "#).await;
        if after_registration {
            mare_binding::exec_gate::fail_next_session_completion_wrap(h.lua());
        } else {
            mare_binding::exec_gate::fail_next_session_completion(h.lua());
        }
        let (ok, err, active, switching, events, lease_ok, exec_ok): (bool, String, String, bool, String, bool, bool) = eval(&h, r#"
            local ok, err = pcall(S.load, S, nil, TARGET)
            local lease = mare.request_lease()
            local exec_ok = pcall(mare.exec.run, {call_id='bad'}, function() error('executed') end)
            return ok, tostring(err), S:info(nil).path, S:switching(nil), table.concat(EVENTS, ','), lease ~= nil, exec_ok
        "#).await;
        let expected = if after_registration { "task handle allocation failure" } else { "spawn failure" };
        assert!(!ok && err.contains("session committed") && err.contains(expected), "{err}");
        assert_eq!(active, path.to_string_lossy());
        assert!(switching && !lease_ok && !exec_ok);
        tokio::task::yield_now().await;
        assert!(events.is_empty(), "completion did not start: {events}");
        assert!(eval::<String>(&h, "return table.concat(EVENTS, ',')").await.is_empty());
        assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        h.shutdown().await;
        assert_eq!(std::fs::read(&path).unwrap(), original);
      }
    }).await
}

#[tokio::test]
async fn disposing_session_during_completion_poison_barrier_survives_reload() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("completion-disposed.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
        expose(&h);
        h.prompt("BEFORE", json!({})).await.unwrap();
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let child_path: String = eval(&h, "local c = S:child(C, {run_id='held', seq=1}); return c.path").await;
        let child_before = std::fs::read(&child_path).unwrap();
        exec(
            &h,
            r#"
            COMPLETION_WAITING = false
            C:on('agent/messages-replaced', function()
                COMPLETION_WAITING = true
                mare.task.sleep(10000)
            end, {priority=math.maxinteger})
        "#,
        )
        .await;
        let loader = h.clone();
        let loading = tokio::task::spawn_local(async move {
            eval::<(bool, String)>(&loader, "local ok, e = pcall(S.load, S, nil, TARGET); return ok, tostring(e)").await
        });
        wait_until(5, "completion listener", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return COMPLETION_WAITING").await }
        })
        .await;
        h.kernel.reload(Some("session")).await.unwrap();
        let (ok, error) = tokio::time::timeout(std::time::Duration::from_secs(5), loading).await.unwrap().unwrap();
        assert!(!ok && error.contains("interrupted"), "{error}");
        assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
        assert_eq!(std::fs::read(child_path).unwrap(), child_before, "child disposal must not write a clean marker");
        let after = std::fs::read(&path).unwrap();
        h.shutdown().await;
        assert_eq!(std::fs::read(&path).unwrap(), after);
    })
    .await
}

#[tokio::test]
async fn pre_mutation_sandbox_restore_failure_falls_back_and_keeps_the_session_usable() {
    local(async {
        for mode in ["throw", "nil", "false"] {
            let env = TestEnv::new().await;
            let path = env.write_session(
                "pre-mutation-sandbox-error.jsonl",
                &[
                    msg("m1", None, "user", "TARGET"),
                    json!({"type":"custom", "kind":"sandbox/mode", "data":{"level":"workspace-write"}}),
                ],
            );
            let h = env.host().faux(json!([{ "text": "OK" }])).build().await;
            expose(&h);
            fake_ui(&h).await;
            global(&h, "TARGET", path.to_string_lossy().to_string());
            global(&h, "FAIL_MODE", mode);
            let (ok, err, active, switching, events, level): (bool, String, String, bool, String, String) = eval(&h, r#"
                EVENTS = {}
                C:on('agent/messages-replaced', function() EVENTS[#EVENTS + 1] = 'messages' end)
                C:on('session/changed', function(e) if e.reason == 'resume' then EVENTS[#EVENTS + 1] = 'changed' end end)
                C:on('session/loaded', function() EVENTS[#EVENTS + 1] = 'loaded' end)
                mare.proc.sandbox.set_current({level='read-only'})
                local sandbox = mare.proc.sandbox.set_current
                local function fail()
                    local message = 'injected sandbox failure'
                    if FAIL_MODE == 'nil' then return nil, message end
                    if FAIL_MODE == 'false' then return false, message end
                    error(message)
                end
                mare.proc.sandbox.set_current = function(spec)
                    if spec and spec.level == 'workspace-write' then return fail() end
                    return sandbox(spec)
                end
                local ok, err = pcall(S.load, S, nil, TARGET)
                mare.proc.sandbox.set_current = sandbox
                return ok, tostring(err), S:info(nil).path, S:switching(nil), table.concat(EVENTS, ','), mare.proc.sandbox.current().level
            "#).await;
            assert!(ok && !switching, "{mode}: {err}");
            assert_eq!(active, path.to_string_lossy());
            assert_eq!(events, "messages,changed,loaded");
            assert_eq!(level, "read-only");
            assert!(notices(&h).await.contains("injected sandbox failure"));
            assert_eq!(h.prompt("NEXT", json!({})).await.unwrap()["text"], "OK");
            h.shutdown().await;
        }
    }).await
}

#[tokio::test]
async fn double_pre_mutation_sandbox_failure_reestablishes_the_known_default() {
    local(async {
        for (default_is_current, mode) in
            [(true, "throw"), (true, "nil"), (true, "false"), (false, "throw"), (false, "nil"), (false, "false")]
        {
            let env = TestEnv::new().await;
            let path = env.write_session(
                "double-pre-mutation-sandbox-error.jsonl",
                &[
                    msg("m1", None, "user", "TARGET"),
                    json!({"type":"custom", "kind":"sandbox/mode", "data":{"level":"workspace-write"}}),
                ],
            );
            let h = env.host().faux(json!([{ "text": "OK" }])).build().await;
            expose(&h);
            fake_ui(&h).await;
            global(&h, "TARGET", path.to_string_lossy().to_string());
            global(&h, "FAIL_MODE", mode);
            global(&h, "DEFAULT_IS_CURRENT", default_is_current);
            let (ok, err, switching, level): (bool, String, bool, String) = eval(
                &h,
                r#"
                mare.proc.sandbox.set_current({level='read-only'})
                if not DEFAULT_IS_CURRENT then S:set_sandbox_mode(nil, 'workspace-write') end
                local setter = mare.proc.sandbox.set_current
                local function fail()
                    if FAIL_MODE == 'nil' then return nil, 'injected failure before mutation' end
                    if FAIL_MODE == 'false' then return false, 'injected failure before mutation' end
                    error('injected failure before mutation')
                end
                mare.proc.sandbox.set_current = function(spec)
                    if spec then return fail() end
                    return setter(spec)
                end
                local ok, err = pcall(S.load, S, nil, TARGET)
                mare.proc.sandbox.set_current = setter
                local p = mare.proc.sandbox.current()
                return ok, tostring(err), S:switching(nil), p and p.level or ''
            "#,
            )
            .await;
            assert!(ok && !switching, "default_current={default_is_current}, {mode}: {err}");
            assert_eq!(level, "read-only", "the safe baseline was reasserted");
            let notices = notices(&h).await;
            assert!(
                notices.contains("captured host PolicyUd snapshot"),
                "the host snapshot revalidates the baseline even when it equals the current policy: {notices}"
            );
            assert_eq!(h.prompt("NEXT", json!({})).await.unwrap()["text"], "OK");
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn fallback_setter_errors_after_policy_mutation_keep_the_poison_barrier() {
    local(async {
        for mode in ["throw", "nil", "false"] {
            let env = TestEnv::new().await;
            let path = env.write_session(
                "fallback-sandbox-after-mutation.jsonl",
                &[
                    msg("m1", None, "user", "TARGET"),
                    json!({"type":"custom", "kind":"sandbox/mode", "data":{"level":"workspace-write"}}),
                ],
            );
            let h = env.host().faux(json!([{ "text": "OK" }])).build().await;
            expose(&h);
            global(&h, "TARGET", path.to_string_lossy().to_string());
            global(&h, "FAIL_MODE", mode);
            let (ok, err, switching, before, after): (bool, String, bool, String, String) = eval(
                &h,
                r#"
                mare.proc.sandbox.set_current({level='read-only'})
                S:set_sandbox_mode(nil, 'workspace-write')
                local before = mare.proc.sandbox.current().level
                local setter, calls = mare.proc.sandbox.set_current, 0
                mare.proc.sandbox.set_current = function(spec)
                    calls = calls + 1
                    if calls == 1 then error('target failed before mutation') end
                    local result = table.pack(setter(spec))
                    if FAIL_MODE == 'nil' then return nil, 'fallback failed after mutation' end
                    if FAIL_MODE == 'false' then return false, 'fallback failed after mutation' end
                    error('fallback failed after mutation')
                    return table.unpack(result, 1, result.n)
                end
                local ok, err = pcall(S.load, S, nil, TARGET)
                mare.proc.sandbox.set_current = setter
                return ok, tostring(err), S:switching(nil), before, mare.proc.sandbox.current().level
            "#,
            )
            .await;
            assert!(
                !ok && switching && err.contains("default policy restore failed after changing policy"),
                "{mode}: {err}"
            );
            assert_eq!(before, "workspace-write");
            assert_eq!(after, "read-only", "fallback actually changed the policy before failing");
            assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
            h.shutdown().await;
        }
    })
    .await
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn failed_running_marker_poison_barrier_blocks_turns() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("running-marker-failure.jsonl", &[msg("m1", None, "user", "TARGET")]);
        let before = std::fs::read(&path).unwrap();
        let h = env.host().build().await;
        expose(&h);
        global(&h, "TARGET", path.to_string_lossy().to_string());
        mare_binding::exec_gate::fail_session_journal_ops(h.lua(), 0, true, false);
        let (ok, error, switching): (bool, String, bool) = eval(
            &h,
            r#"
            local ok, err = pcall(S.load, S, nil, TARGET)
            return ok, tostring(err), S:switching(nil)
        "#,
        )
        .await;
        assert!(!ok && error.contains("injected journal append failure") && switching, "{error}");
        assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
        h.shutdown().await;
        assert_eq!(std::fs::read(&path).unwrap(), before);
    })
    .await
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn journal_transition_failures_poison_and_refuse_further_work() {
    local(async {
        for (activations, append, close) in [(1, false, false), (2, false, false), (0, true, false), (0, false, true)] {
            let env = TestEnv::new().await;
            let path = env.write_session("journal-failure.jsonl", &[msg("m1", None, "user", "TARGET")]);
            let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
            expose(&h);
            h.prompt("BEFORE", json!({})).await.unwrap();
            global(&h, "TARGET", path.to_string_lossy().to_string());
            mare_binding::exec_gate::fail_session_journal_ops(h.lua(), activations, append, close);
            let (ok, err, switching): (bool, String, bool) = eval(
                &h,
                r#"
                local ok, err = pcall(S.load, S, nil, TARGET)
                return ok, tostring(err), S:switching(nil)
            "#,
            )
            .await;
            let expected = if activations > 0 {
                "activation"
            } else if append {
                "close marker"
            } else {
                "close failed"
            };
            assert!(!ok && err.contains(expected), "{err}");
            if activations == 2 {
                assert!(err.contains("previous journal restore failed"), "{err}");
            }
            assert!(switching);
            assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
            let after = std::fs::read(&path).unwrap();
            h.shutdown().await;
            assert_eq!(std::fs::read(&path).unwrap(), after, "shutdown must not append to the target");
        }
    })
    .await
}

#[tokio::test]
async fn reported_request_recovery_failure_blocks_turns_and_preserves_events() {
    local(async {
        for mode in ["nil", "false"] {
            let env = TestEnv::new().await;
            let path = env.write_session("reported-recovery-failure.jsonl", &[
                msg("m1", None, "user", "TARGET"),
                json!({"type":"custom", "kind":"agent/request", "data":{"request_id":"r1", "attempt":0}}),
            ]);
            let h = env.host().build().await;
            expose(&h);
            global(&h, "TARGET", path.to_string_lossy().to_string());
            global(&h, "MODE", mode);
            let (ok, err, switching, events): (bool, String, bool, String) = eval(&h, r#"
                EVENTS = {}
                C:on('agent/messages-replaced', function() EVENTS[#EVENTS + 1] = 'messages' end)
                C:on('session/changed', function(e) if e.reason == 'resume' then EVENTS[#EVENTS + 1] = 'changed' end end)
                C:on('session/loaded', function() EVENTS[#EVENTS + 1] = 'loaded' end)
                local original = A.set_pending_request
                A.set_pending_request = function()
                    if MODE == 'nil' then return nil, 'recovery refused' end
                    return false, 'recovery refused'
                end
                local ok, err = pcall(S.load, S, nil, TARGET)
                A.set_pending_request = original
                return ok, tostring(err), S:switching(nil), table.concat(EVENTS, ',')
            "#).await;
            assert!(!ok && err.contains("recovery refused"), "{mode}: {err}");
            assert!(switching);
            assert_eq!(events, "messages,changed,loaded");
            assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
            h.shutdown().await;
        }
    }).await
}

#[tokio::test]
async fn unavailable_resume_settings_leave_a_usable_session() {
    local(async {
        for record in [
            json!({"type":"model", "model":"missing-provider/model", "effort":"invalid", "at":"m1"}),
            json!({"type":"model", "model":"faux/echo", "effort":"invalid", "at":"m1"}),
        ] {
            let env = TestEnv::new().await;
            let path = env.write_session("unavailable-settings.jsonl", &[msg("m1", None, "user", "TARGET"), record]);
            let h = env.host().faux(json!([{ "text": "OK" }])).build().await;
            expose(&h);
            fake_ui(&h).await;
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "TARGET", path.to_string_lossy().to_string());
            let default_effort: Option<String> = eval(&h, "return L:raw_effort(nil)").await;
            exec(&h, r#"L:set_effort(nil, "high", {save=false}); L:set_model(nil, "faux/echo2", {save=false})"#).await;
            let (ok, err, switching): (bool, String, bool) = eval(
                &h,
                r#"
                local ok, err = pcall(S.load, S, nil, TARGET)
                return ok, tostring(err), S:switching(nil)
            "#,
            )
            .await;
            assert!(ok && !switching, "{err}");
            assert_eq!(eval::<String>(&h, "return L:current(nil).ref").await, "faux/echo");
            assert!(notices(&h).await.contains("not restored"));
            assert_eq!(eval::<Option<String>>(&h, "return L:raw_effort(nil)").await, default_effort);
            let entries = std::fs::read_to_string(&path).unwrap();
            assert_eq!(entries.lines().filter(|l| l.contains("\"type\":\"model\"")).count(), 1);
            assert_eq!(h.prompt("NEXT", json!({})).await.unwrap()["text"], "OK");
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn failed_restore_warning_notification_does_not_poison_the_session() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "notification-failure.jsonl",
            &[msg("m1", None, "user", "TARGET"), json!({"type":"model", "model":"missing-provider/model", "at":"m1"})],
        );
        let h = env.host().faux(json!([{ "text": "OK" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (ok, err, switching): (bool, String, bool) = eval(
            &h,
            r#"
            local notify = ui.notify
            ui.notify = function(note, ...)
                if tostring(note):find('session model not restored', 1, true) then
                    error('warning notification unavailable')
                end
                return notify(note, ...)
            end
            local ok, err = pcall(S.load, S, nil, TARGET)
            return ok, tostring(err), S:switching(nil)
        "#,
        )
        .await;
        assert!(ok && !switching, "{err}");
        assert_eq!(h.prompt("NEXT", json!({})).await.unwrap()["text"], "OK");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn missing_sandbox_root_does_not_block_resume() {
    local(async {
        let env = TestEnv::new().await;
        let missing = env.cwd.join("missing-root");
        let kept = env.cwd.join("kept-root");
        std::fs::create_dir(&kept).unwrap();
        let path = env.write_session("missing-root.jsonl", &[msg("m1", None, "user", "TARGET"), json!({"type":"custom", "kind":"sandbox/mode", "data":{"level":"workspace-write", "writable":[missing, kept]}})]);
        let h = env.host().faux(json!([{ "text": "OK" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (ok, err, switching): (bool, String, bool) = eval(&h, r#"
            local ok, err = pcall(S.load, S, nil, TARGET)
            return ok, tostring(err), S:switching(nil)
        "#).await;
        assert!(ok && !switching, "{err}");
        assert!(notices(&h).await.contains("no longer exists"));
        assert_eq!(eval::<usize>(&h, "return #mare.proc.sandbox.current().writable").await, 1);
        let entries = std::fs::read_to_string(&path).unwrap();
        assert_eq!(entries.lines().filter(|l| l.contains("sandbox/mode")).count(), 1);
        assert_eq!(h.prompt("NEXT", json!({})).await.unwrap()["text"], "OK");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn model_setter_failures_warn_and_keep_the_session_usable() {
    local(async {
        for mode in ["throw", "nil", "false"] {
            let env = TestEnv::new().await;
            let path = env.write_session("model-failure.jsonl", &[msg("m1", None, "user", "TARGET"), json!({"type":"model", "model":"faux/echo", "at":"m1"})]);
            let h = env.host().faux(json!([{ "text": "OK" }])).build().await;
            expose(&h);
            fake_ui(&h).await;
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "TARGET", path.to_string_lossy().to_string());
            global(&h, "FAIL_MODE", mode);
            let (ok, err, switching, events): (bool, String, bool, String) = eval(&h, r#"
                EVENTS = {}
                C:on('agent/messages-replaced', function() EVENTS[#EVENTS + 1] = 'messages' end)
                C:on('session/changed', function(e) if e.reason == 'resume' then EVENTS[#EVENTS + 1] = 'changed' end end)
                C:on('session/loaded', function() EVENTS[#EVENTS + 1] = 'loaded' end)
                local original = L.set_model
                L.set_model = function()
                    if FAIL_MODE == 'nil' then return nil, 'injected model failure' end
                    if FAIL_MODE == 'false' then return false, 'injected model failure' end
                    error('injected model failure')
                end
                local ok, err = pcall(S.load, S, nil, TARGET)
                L.set_model = original
                return ok, tostring(err), S:switching(nil), table.concat(EVENTS, ',')
            "#).await;
            assert!(ok && !switching, "{mode}: {err}");
            assert_eq!(events, "messages,changed,loaded");
            assert!(notices(&h).await.contains("injected model failure"));
            assert_eq!(eval::<String>(&h, "return L:current(nil).ref").await, "faux/echo");
            assert_eq!(h.prompt("NEXT", json!({})).await.unwrap()["text"], "OK");
            h.shutdown().await;
        }
    }).await
}

#[tokio::test]
async fn effort_setter_failures_warn_and_restore_the_model_default() {
    local(async {
        for mode in ["throw", "nil", "false"] {
            let env = TestEnv::new().await;
            let path = env.write_session(
                "effort-failure.jsonl",
                &[
                    msg("m1", None, "user", "TARGET"),
                    json!({"type":"model", "model":"faux/echo", "effort":"high", "at":"m1"}),
                ],
            );
            let h = env.host().faux(json!([{ "text": "OK" }])).build().await;
            expose(&h);
            fake_ui(&h).await;
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "TARGET", path.to_string_lossy().to_string());
            global(&h, "FAIL_MODE", mode);
            let default_effort: Option<String> = eval(&h, "return L:raw_effort(nil)").await;
            exec(&h, r#"L:set_effort(nil, "low", {save=false})"#).await;
            let (ok, err, switching, model): (bool, String, bool, String) = eval(
                &h,
                r#"
                local setter = L.set_effort
                L.set_effort = function(_, effort)
                    if FAIL_MODE == 'nil' then return nil, 'injected effort failure' end
                    if FAIL_MODE == 'false' then return false, 'injected effort failure' end
                    error('injected effort failure')
                end
                local ok, err = pcall(S.load, S, nil, TARGET)
                L.set_effort = setter
                return ok, tostring(err), S:switching(nil), L:current(nil).ref
            "#,
            )
            .await;
            assert!(ok && !switching, "{mode}: {err}");
            assert_eq!(model, "faux/echo");
            assert!(notices(&h).await.contains("injected effort failure"));
            assert_eq!(eval::<Option<String>>(&h, "return L:raw_effort(nil)").await, default_effort);
            assert_eq!(h.prompt("NEXT", json!({})).await.unwrap()["text"], "OK");
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn unavailable_model_without_a_default_keeps_session_open_and_refuses_the_turn() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "no-model-default.jsonl",
            &[
                msg("m1", None, "user", "TARGET"),
                json!({"type":"model", "model":"missing-provider/model", "effort":"invalid", "at":"m1"}),
            ],
        );
        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (ok, err, switching, model_selected): (bool, String, bool, bool) = eval(
            &h,
            r#"
            local ok, err = pcall(S.load, S, nil, TARGET)
            return ok, tostring(err), S:switching(nil), L:current(nil) ~= nil
        "#,
        )
        .await;
        assert!(ok && !switching && !model_selected, "{err}");
        let notices = notices(&h).await;
        assert!(notices.contains("session model not restored"), "{notices}");
        assert!(notices.contains("no available default model"), "{notices}");
        let request = h.prompt("NEXT", json!({})).await.unwrap();
        assert_eq!(request["not_sent"], true, "{request}");
        assert!(request["error"].as_str().unwrap().contains("no model"), "{request}");
        assert!(!request["error"].as_str().unwrap().contains("session committed"), "{request}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn enabled_permissions_default_survives_resume_and_new_without_session_policy_records() {
    local(async {
        for (preset, expected) in [("auto", "workspace-write"), ("full-access", "")] {
            let env = TestEnv::new().await;
            let path = env.write_session("permissions-default.jsonl", &[msg("m1", None, "user", "HISTORY")]);
            let mut builder = env
                .host()
                .faux(json!([{ "text": "OK" }]))
                .args(json!({"trust":"trusted"}))
                .config(json!({"permission":preset, "plugins":{"permissions":{"enabled":true}}}));
            builder.opts.project_trusted = true;
            let h = builder.build().await;
            expose(&h);
            global(&h, "TARGET", path.to_string_lossy().to_string());
            let initial: String = eval(&h, "local p=mare.proc.sandbox.current(); return p and p.level or ''").await;
            assert_eq!(initial, expected, "the enabled {preset} default is active at startup");
            let (ok, err, switching, resumed): (bool, String, bool, String) = eval(
                &h,
                r#"
                local ok, err = pcall(S.load, S, nil, TARGET)
                local p = mare.proc.sandbox.current()
                return ok, tostring(err), S:switching(nil), p and p.level or ''
            "#,
            )
            .await;
            assert!(ok && !switching, "{preset}: {err}");
            assert_eq!(resumed, expected, "a session without policy records keeps the configured default");

            exec(&h, r#"S:set_sandbox_mode(nil, 'read-only')"#).await;
            assert_eq!(eval::<String>(&h, "return mare.proc.sandbox.current().level").await, "read-only");
            exec(&h, r#"S:new(nil)"#).await;
            let new_session: String = eval(&h, "local p=mare.proc.sandbox.current(); return p and p.level or ''").await;
            assert_eq!(new_session, expected, "new restores {preset} after a session override");
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn failed_restored_permission_preset_blocks_prompts_and_preserves_the_session_record() {
    local(async {
        for preset in ["read-only", "auto"] {
            let env = TestEnv::new().await;
            let path = env.write_session(
                "permission-restore-noop.jsonl",
                &[
                    msg("m1", None, "user", "HISTORY"),
                    json!({"type":"custom", "kind":"permission/preset", "data":{"preset":preset}}),
                ],
            );
            let mut builder = env
                .host()
                .faux(json!([{ "text": "MUST NOT BE SENT" }]))
                .args(json!({"trust":"trusted"}))
                .config(json!({"permission":"full-access", "plugins":{"permissions":{"enabled":true}}}));
            builder.opts.project_trusted = true;
            let h = builder.build().await;
            expose(&h);
            fake_ui(&h).await;
            global(&h, "S", h.service_table("session").unwrap());
            global(&h, "P", h.service_table("permissions").unwrap());
            global(&h, "TARGET", path.to_string_lossy().to_string());
            let (ok, err, current_is_full, active_preset): (bool, String, bool, String) = eval(
                &h,
                r#"
                S.set_sandbox_mode = function() return nil end
                local ok, err = pcall(S.load, S, nil, TARGET)
                return ok, tostring(err), mare.proc.sandbox.current() == nil, P:preset()
            "#,
            )
            .await;
            assert!(ok, "session itself should load: {err}");
            assert!(current_is_full, "fixture must expose the no-op setter hazard");
            assert_eq!(active_preset, "off", "a failed restore must not claim a preset is active");
            let request = h.prompt("NEXT", json!({})).await.unwrap();
            assert_eq!(request["not_sent"], true, "unrestored {preset} must not run a prompt: {request}");
            assert!(
                request["error"].as_str().unwrap_or_default().contains("permission sandbox could not be restored"),
                "the refusal needs a visible reason: {request}"
            );
            assert!(
                notices(&h).await.contains("permission sandbox could not be restored"),
                "notify the user when the persisted preset cannot be applied"
            );
            let (count, saved): (usize, String) =
                eval(&h, "local rs=S:records(nil, 'permission/preset'); return #rs, rs[#rs].preset").await;
            assert_eq!(
                (count, saved.as_str()),
                (1, preset),
                "failed restoration must preserve saved permission intent"
            );
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn replacement_session_setter_restores_saved_read_and_auto_presets() {
    local(async {
        for (preset, expected_level) in [("read-only", "read-only"), ("auto", "workspace-write")] {
            let env = TestEnv::new().await;
            let path = env.write_session(
                "permission-restore-replacement.jsonl",
                &[
                    msg("m1", None, "user", "HISTORY"),
                    json!({"type":"custom", "kind":"permission/preset", "data":{"preset":preset}}),
                ],
            );
            let mut builder = env
                .host()
                .faux(json!([{ "text": "prompt completed" }]))
                .args(json!({"trust":"trusted"}))
                .config(json!({"permission":"full-access", "plugins":{"permissions":{"enabled":true}}}));
            builder.opts.project_trusted = true;
            let h = builder.build().await;
            expose(&h);
            fake_ui(&h).await;
            global(&h, "S", h.service_table("session").unwrap());
            global(&h, "P", h.service_table("permissions").unwrap());
            global(&h, "TARGET", path.to_string_lossy().to_string());
            let (ok, err, level, active_preset): (bool, String, String, String) = eval(
                &h,
                r#"
                local host_set = mare.proc.sandbox.set_current
                S.set_sandbox_mode = function(_, _, spec) return host_set(spec) end
                local ok, err = pcall(S.load, S, nil, TARGET)
                local current = mare.proc.sandbox.current()
                return ok, tostring(err), current and current.level or '', P:preset()
            "#,
            )
            .await;
            assert!(ok, "a replacement implementing set_sandbox_mode must restore {preset}: {err}");
            assert_eq!(level, expected_level);
            assert_eq!(active_preset, preset);
            let request = h.prompt("NEXT", json!({})).await.unwrap();
            assert_eq!(request["text"], "prompt completed", "a valid replacement remains usable: {request}");
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn runtime_replacement_setter_mutation_restores_the_host_policy_and_blocks_prompts() {
    local(async {
        let env = TestEnv::new().await;
        let mut builder = env
            .host()
            .faux(json!([{ "text": "MUST NOT BE SENT" }]))
            .args(json!({"trust":"trusted"}))
            .config(json!({"permission":"auto", "plugins":{"permissions":{"enabled":true}}}));
        builder.opts.project_trusted = true;
        let h = builder.build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "S", h.service_table("session").unwrap());
        global(&h, "P", h.service_table("permissions").unwrap());
        let (ok, err, level, preset): (bool, String, String, String) = eval(
            &h,
            r#"
            local host_set = mare.proc.sandbox.set_current
            S.set_sandbox_mode = function(_, _, _)
                host_set(false)
                return nil
            end
            local ok, err = P:set(nil, 'read-only')
            local current = mare.proc.sandbox.current()
            return ok ~= nil, tostring(err), current and current.level or '', P:preset()
        "#,
        )
        .await;
        assert!(!ok, "the replacement setter did not apply READ; this transition must fail: {err}");
        assert_eq!(level, "workspace-write", "the prior host policy must be restored after the bad mutation");
        assert_eq!(preset, "off", "failed switching must not claim READ or the prior preset is active");
        let request = h.prompt("NEXT", json!({})).await.unwrap();
        assert_eq!(request["not_sent"], true, "failed setter must block the next prompt: {request}");
        assert!(
            request["error"].as_str().unwrap_or_default().contains("permission sandbox could not be restored"),
            "the blocked request needs a user-visible reason: {request}"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn invalid_existing_sandbox_root_warns_and_falls_back_to_the_base_policy() {
    local(async {
        let env = TestEnv::new().await;
        let bad = env.cwd.join("not-a-directory");
        std::fs::write(&bad, "file").unwrap();
        let path = env.write_session(
            "bad-root.jsonl",
            &[
                msg("m1", None, "user", "TARGET"),
                json!({"type":"custom", "kind":"sandbox/mode", "data":{"level":"workspace-write", "writable":[bad]}}),
            ],
        );
        let mut builder = env
            .host()
            .faux(json!([{ "text": "OK" }]))
            .args(json!({"trust":"trusted"}))
            .config(json!({"permission":"auto", "plugins":{"permissions":{"enabled":true}}}));
        builder.opts.project_trusted = true;
        let h = builder.build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (ok, err, switching, level): (bool, String, bool, String) = eval(
            &h,
            r#"
            local ok, err = pcall(S.load, S, nil, TARGET)
            local p = mare.proc.sandbox.current()
            return ok, tostring(err), S:switching(nil), p and p.level or ''
        "#,
        )
        .await;
        assert!(ok && !switching, "{err}");
        assert_eq!(level, "workspace-write", "invalid session roots fall back to the enabled permissions preset");
        assert!(notices(&h).await.contains("sandbox mode not restored"));
        assert_eq!(h.prompt("NEXT", json!({})).await.unwrap()["text"], "OK");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn resume_setter_failure_after_mutation_must_poison() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "setter-after-mutation.jsonl",
            &[msg("m1", None, "user", "TARGET"), json!({"type":"model", "model":"faux/echo2", "at":"m1"})],
        );
        let h = env.host().faux(json!([{ "text": "OK" }])).build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (ok, err, switching): (bool, String, bool) = eval(
            &h,
            r#"
            local setter = L.set_model
            L.set_model = function(...)
                setter(...)
                error('setter failed after mutation')
            end
            local ok, err = pcall(S.load, S, nil, TARGET)
            L.set_model = setter
            return ok, tostring(err), S:switching(nil)
        "#,
        )
        .await;
        assert!(!ok && switching && err.contains("setter failed after mutation"), "{err}");
        assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn unavailable_record_restores_default_alias_pinned_effort() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("default-alias.jsonl", &[msg("m1", None, "user", "TARGET"), json!({"type":"model", "model":"missing-provider/model", "at":"m1"})]);
        let h = env.host().config(json!({"model":"fast", "model_aliases":{"fast":"faux/echo"}, "model_alias_params":{"fast":{"effort":"low"}}, "plugins":{"provider-faux":{"script_json":json!([{ "text":"OK" }]).to_string()}}})).build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(&h, r#"L:set_model(nil, "faux/echo", {save=false}); L:set_effort(nil, "high", {save=false}); S:load(nil, TARGET)"#).await;
        assert_eq!(eval::<String>(&h, "return L:effort(nil)").await, "low");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn fallback_must_not_select_unavailable_provider_model() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "unavailable-provider.jsonl",
            &[msg("m1", None, "user", "TARGET"), json!({"type":"model", "model":"faux/echo", "at":"m1"})],
        );
        let h = env.host().faux(json!([{ "text":"OK" }])).build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (has_default, configured, selected): (bool, bool, bool) = eval(
            &h,
            r#"
            local p = L:provider(nil, 'faux')
            local current = L:current(nil)
            local resolve = L.resolve
            L.resolve = function(self, caller, ref)
                if current and ref == current.ref then return nil end
                return resolve(self, caller, ref)
            end
            p.unavailable_for = function() return 'route disabled' end
            return p.default_model ~= nil, not p.is_configured or p.is_configured(), L:current(nil) ~= nil
        "#,
        )
        .await;
        assert!(has_default && configured, "fixture must have a configured default model");
        assert!(!selected, "current() selected a configured provider's unavailable default");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn missing_root_beneath_symlink_is_not_silently_omitted() {
    local(async {
        let env = TestEnv::new().await;
        let real = env.cwd.join("real");
        std::fs::create_dir(&real).unwrap();
        let child = real.join("child");
        std::fs::create_dir(&child).unwrap();
        let link = env.cwd.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let path = env.write_session("symlink-root.jsonl", &[msg("m1", None, "user", "TARGET"), json!({"type":"custom", "kind":"sandbox/mode", "data":{"level":"workspace-write", "writable":[link.join("child").join("missing")]}})]);
        let h = env.host().faux(json!([{ "text": "OK" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (ok, err, switching, level): (bool, String, bool, String) = eval(&h, r#"
            mare.proc.sandbox.set_current({level='read-only'})
            local ok, err = pcall(S.load, S, nil, TARGET)
            local p = mare.proc.sandbox.current()
            return ok, tostring(err), S:switching(nil), p and p.level or ''
        "#).await;
        assert!(ok && !switching, "{err}");
        assert_eq!(level, "read-only");
        assert!(notices(&h).await.contains("sandbox mode not restored"));
        assert_eq!(h.prompt("NEXT", json!({})).await.unwrap()["text"], "OK");
        h.shutdown().await;
    }).await
}

#[cfg(unix)]
#[tokio::test]
async fn non_directory_sandbox_ancestor_falls_back_to_the_base_policy() {
    local(async {
        let env = TestEnv::new().await;
        let parent = env.cwd.join("file-parent");
        std::fs::write(&parent, "not a directory").unwrap();
        let root = parent.join("root");
        let path = env.write_session(
            "invalid-root-ancestor.jsonl",
            &[
                msg("m1", None, "user", "TARGET"),
                json!({"type":"custom", "kind":"sandbox/mode", "data":{"level":"workspace-write", "writable":[root]}}),
            ],
        );
        let h = env.host().faux(json!([{ "text": "OK" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (ok, err, switching, level): (bool, String, bool, String) = eval(
            &h,
            "mare.proc.sandbox.set_current({level='read-only'}); local ok, err = pcall(S.load, S, nil, TARGET); local p = mare.proc.sandbox.current(); return ok, tostring(err), S:switching(nil), p and p.level or ''",
        )
        .await;
        assert!(ok && !switching, "{err}");
        assert_eq!(level, "read-only");
        assert!(notices(&h).await.contains("sandbox mode not restored"));
        assert_eq!(h.prompt("NEXT", json!({})).await.unwrap()["text"], "OK");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn removed_root_in_captured_base_is_pruned_after_lua_setters_fail() {
    local(async {
        let env = TestEnv::new().await;
        let mut default_roots = vec![env.cwd.clone()];
        for path in [
            Some(std::path::PathBuf::from("/tmp")),
            Some(std::env::temp_dir()),
            std::env::var_os("TMPDIR").map(Into::into),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(path) = dunce::canonicalize(path) {
                default_roots.push(path);
            }
        }
        let mut candidates = vec![std::path::PathBuf::from("/var/tmp")];
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(home.into());
        }
        let parent = candidates
            .into_iter()
            .filter(|path| path.is_dir())
            .map(|path| dunce::canonicalize(path).unwrap())
            .find(|path| !default_roots.iter().any(|root| mare_binding::ossandbox::path_within(path, root)))
            .expect("a temporary parent outside the default workspace/temp roots");
        let outside = tempfile::Builder::new().prefix("mare-stale-extra-").tempdir_in(&parent).unwrap();
        let extra = dunce::canonicalize(outside.path()).unwrap();
        let extra_text = extra.to_string_lossy().to_string();
        let mut builder = env
            .host()
            .faux(json!([{ "text": "OK" }]))
            .args(json!({"trust":"trusted"}))
            .config(json!({"permission":"auto", "plugins":{"permissions":{"enabled":true, "writable":[extra]}}}));
        builder.opts.project_trusted = true;
        let h = builder.build().await;
        expose(&h);
        fake_ui(&h).await;
        let current_roots: Vec<String> = eval(&h, "local p=mare.proc.sandbox.current(); return p.writable").await;
        assert!(
            current_roots.iter().any(|root| root == &extra_text),
            "base preset must grant the configured extra: {current_roots:?}"
        );
        assert!(
            !current_roots
                .iter()
                .map(std::path::PathBuf::from)
                .filter(|root| root != &extra)
                .any(|root| mare_binding::ossandbox::path_within(&extra, &root)),
            "the extra must not be writable through a workspace/temp parent"
        );
        let session_path = env.write_session(
            "stale-default-root.jsonl",
            &[
                msg("m1", None, "user", "TARGET"),
                json!({"type":"custom", "kind":"sandbox/mode", "data":{"level":"read-only"}}),
            ],
        );
        global(&h, "TARGET", session_path.to_string_lossy().to_string());
        std::fs::remove_dir(&extra).unwrap();

        let (ok, err, switching, level): (bool, String, bool, String) = eval(
            &h,
            r#"
            local setter = mare.proc.sandbox.set_current
            mare.proc.sandbox.set_current = function(spec)
                if spec then return nil, 'injected setter failure before mutation' end
                return setter(spec)
            end
            local ok, err = pcall(S.load, S, nil, TARGET)
            mare.proc.sandbox.set_current = setter
            local p = mare.proc.sandbox.current()
            return ok, tostring(err), S:switching(nil), p and p.level or ''
        "#,
        )
        .await;
        assert!(ok && !switching, "{err}");
        assert_eq!(level, "workspace-write");
        assert!(notices(&h).await.contains("no longer exists"));
        std::fs::create_dir(&extra).unwrap();
        global(&h, "OUTSIDE", extra.to_string_lossy().to_string());
        let write_allowed: bool = eval(&h, "return mare.proc.sandbox.check('write', OUTSIDE .. '/new-file')").await;
        assert!(!write_allowed, "a recreated root omitted during fallback must stay outside the policy");
        assert_eq!(h.prompt("NEXT", json!({})).await.unwrap()["text"], "OK");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn sandbox_setter_failure_after_policy_mutation_keeps_the_poison_barrier() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "sandbox-setter-after-mutation.jsonl",
            &[
                msg("m1", None, "user", "TARGET"),
                json!({"type":"custom", "kind":"sandbox/mode", "data":{"level":"workspace-write"}}),
            ],
        );
        let h = env.host().faux(json!([{ "text": "OK" }])).build().await;
        expose(&h);
        global(&h, "TARGET", path.to_string_lossy().to_string());
        let (ok, err, switching, level): (bool, String, bool, String) = eval(
            &h,
            r#"
            mare.proc.sandbox.set_current({level='read-only'})
            local setter = mare.proc.sandbox.set_current
            mare.proc.sandbox.set_current = function(spec, ...)
                local result = table.pack(setter(spec, ...))
                if spec and spec.level == 'workspace-write' then error('setter failed after policy mutation') end
                return table.unpack(result, 1, result.n)
            end
            local ok, err = pcall(S.load, S, nil, TARGET)
            mare.proc.sandbox.set_current = setter
            local current = mare.proc.sandbox.current()
            return ok, tostring(err), S:switching(nil), current and current.level or ''
        "#,
        )
        .await;
        assert!(!ok && switching && err.contains("setter failed after policy mutation"), "{err}");
        assert_eq!(level, "workspace-write", "the policy did mutate before the setter failed");
        assert!(h.prompt("MUST-NOT-RUN", json!({})).await.is_err());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn resume_model_listener_failure_poison_barrier() {
    local(async {
        for effort in [false, true] {
            let env = TestEnv::new().await;
            let record = if effort {
                json!({"type":"model", "effort":"high", "at":"m1"})
            } else {
                json!({"type":"model", "model":"faux/echo2", "at":"m1"})
            };
            let path = env.write_session("listener-failure.jsonl", &[msg("m1", None, "user", "TARGET"), record]);
            let h = env.host().faux(json!([{ "text":"OK" }])).build().await;
            expose(&h);
            global(&h, "TARGET", path.to_string_lossy().to_string());
            let (ok, err, switching): (bool, String, bool) = eval(
                &h,
                r#"
                C:on_local('llm/model-changed', function() error('listener failure') end, {priority=math.maxinteger})
                local ok, e = pcall(S.load, S, nil, TARGET)
                return ok, tostring(e), S:switching(nil)
            "#,
            )
            .await;
            assert!(!ok && switching && err.contains("listener failure"), "effort={effort}: {err}");
            assert!(h.prompt("MMUST-NOT-RUN", json!({})).await.is_err());
            h.shutdown().await;
        }
    })
    .await
}
