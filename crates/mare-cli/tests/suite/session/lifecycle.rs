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
