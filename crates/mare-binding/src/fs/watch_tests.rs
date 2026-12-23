use super::*;

#[tokio::test]
async fn idle_watch_does_not_scan_repeatedly_every_25ms() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a.txt"), "hello").unwrap();

            let lua = Lua::new();
            let changes = Rc::new(RefCell::new(Vec::<Vec<String>>::new()));
            let changes_cb = Rc::clone(&changes);
            let cb = mare_shared::lua::reg::test_sync_fn(&lua, move |_, ev: Table| {
                let paths: Vec<String> = ev.get("changed_paths")?;
                changes_cb.borrow_mut().push(paths);
                Ok(())
            })
            .unwrap();

            let handle = start_watch(&lua, dir.path(), ".", cb).await.unwrap();
            SNAPSHOT_TREE_CALLS.store(0, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(300)).await;
            let idle_scans = SNAPSHOT_TREE_CALLS.load(Ordering::SeqCst);
            // 25ms ticker previously did ~12 full scans in 300ms while idle; should be <= 2.
            assert!(idle_scans <= 2, "idle watch scanned {idle_scans} times in 300ms");

            // Modifications are still observed promptly.
            std::fs::write(dir.path().join("b.txt"), "world").unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while changes.borrow().is_empty() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                changes.borrow().iter().flatten().any(|p| p.ends_with("b.txt")),
                "expected b.txt change notification, got: {:?}",
                *changes.borrow()
            );

            handle.get::<Function>("stop").unwrap().call_async::<()>(()).await.unwrap();
            assert_eq!(active_watch_count(), 0);
        })
        .await;
}

#[test]
fn snapshot_tree_caps_deterministically_across_large_directories() {
    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("big");
    let extra = dir.path().join("zzz_extra");
    std::fs::create_dir_all(&big).unwrap();
    std::fs::create_dir_all(&extra).unwrap();
    for i in 0..(WATCH_MAX_ENTRIES + 200) {
        std::fs::write(big.join(format!("f_{i:05}.txt")), "").unwrap();
    }
    std::fs::write(extra.join("never.txt"), "").unwrap();

    let snap = snapshot_tree(dir.path(), None).unwrap();
    assert!(snap.truncated);
    assert_eq!(snap.entries.len(), WATCH_MAX_ENTRIES);
    assert!(!snap.entries.keys().any(|p| p.ends_with("never.txt")));
}

#[test]
fn snapshot_tree_repasses_after_mid_scan_deletions_without_false_untruncated() {
    struct HookGuard;
    impl Drop for HookGuard {
        fn drop(&mut self) {
            *BEFORE_SNAPSHOT_STAT.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
    let _hook_guard = HookGuard;

    let dir = tempfile::tempdir().unwrap();
    for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
        std::fs::write(dir.path().join(name), "").unwrap();
    }
    // Budget = 4 total (root + 3 files); cap = 4 (`a`, `b`, `c`, `d`) evicts `e.txt`.
    // Deleting `a.txt` and `b.txt` after heap selection leaves 2 vanishing (`c`, `d` remain)
    // plus evicted `e.txt`, so the re-pass must pick up `e.txt` and reach exact full budget,
    // and deleting `b.txt` alone must STILL report `truncated = true` because `d` + `e` overflow.
    let target_b = dir.path().join("b.txt");
    let once = std::sync::atomic::AtomicBool::new(false);
    *BEFORE_SNAPSHOT_STAT.lock().unwrap() = Some(Box::new(move |_| {
        if !once.swap(true, Ordering::SeqCst) {
            let _ = std::fs::remove_file(&target_b);
        }
    }));
    let snap = snapshot_tree_with_limit(dir.path(), None, 4).unwrap();
    *BEFORE_SNAPSHOT_STAT.lock().unwrap() = None;
    assert_eq!(snap.entries.len(), 4);
    assert!(snap.truncated, "evicted e.txt must keep truncated=true when one kept entry vanished");
    assert!(snap.entries.keys().any(|p| p.ends_with("a.txt")));
    assert!(snap.entries.keys().any(|p| p.ends_with("c.txt")));
    assert!(snap.entries.keys().any(|p| p.ends_with("d.txt")));

    // Delete two kept entries (`a` and `c`) mid-scan on another directory so only `d` fits in
    // pass 1 (< cap) and pass 2 (> cutoff) picks up `e` and `f` and reports `truncated = true`.
    let dir2 = tempfile::tempdir().unwrap();
    for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "f.txt"] {
        std::fs::write(dir2.path().join(name), "").unwrap();
    }
    let target_a2 = dir2.path().join("a.txt");
    let target_b2 = dir2.path().join("b.txt");
    let once2 = std::sync::atomic::AtomicBool::new(false);
    *BEFORE_SNAPSHOT_STAT.lock().unwrap() = Some(Box::new(move |_| {
        if !once2.swap(true, Ordering::SeqCst) {
            let _ = std::fs::remove_file(&target_a2);
            let _ = std::fs::remove_file(&target_b2);
        }
    }));
    let snap2 = snapshot_tree_with_limit(dir2.path(), None, 4).unwrap();
    *BEFORE_SNAPSHOT_STAT.lock().unwrap() = None;
    assert_eq!(snap2.entries.len(), 4);
    assert!(snap2.truncated, "re-pass must discover e.txt and f.txt and report truncated=true");
    assert!(snap2.entries.keys().any(|p| p.ends_with("e.txt")));
}

#[tokio::test]
async fn watch_retains_registration_exec_ceiling_drops_forbidden_diffs_and_alerts_truncation_recovery() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let ws = dunce::canonicalize(dir.path()).unwrap();
            let visible = ws.join("visible.txt");
            let exec_secret = ws.join("exec_secret.txt");
            let dyn_secret = ws.join("dyn_secret.txt");
            std::fs::write(&visible, "v1").unwrap();
            std::fs::write(&exec_secret, "s1").unwrap();
            std::fs::write(&dyn_secret, "d1").unwrap();

            let lua = Lua::new();
            let mare = lua.create_table().unwrap();
            mare.set("cwd", ws.to_string_lossy().into_owned()).unwrap();
            crate::exec_ctx::install(&lua, &mare).unwrap();
            crate::proc::install(&lua, &mare, ws.to_string_lossy().into_owned()).unwrap();
            lua.globals().set("mare", mare).unwrap();

            // 1. Register watch inside a narrower ExecCtx ceiling (`deny_read = { "exec_secret.txt" }`)
            // while session sandbox is off; ExecCtx ceiling must persist after `exec.run` exits!
            type WatchEvents = Rc<RefCell<Vec<(Vec<String>, bool)>>>;
            let events: WatchEvents = Rc::new(RefCell::new(Vec::new()));
            let events_cb = Rc::clone(&events);
            let exec_cb = mare_shared::lua::reg::test_sync_fn(&lua, move |_, ev: Table| {
                let paths: Vec<String> = ev.get("changed_paths")?;
                let trunc: bool = ev.get("truncated")?;
                events_cb.borrow_mut().push((paths, trunc));
                Ok(())
            })
            .unwrap();

            let start_fn = mare_shared::lua::reg::test_async_fn(&lua, {
                let ws = ws.clone();
                move |lua, cb: Function| {
                    let ws = ws.clone();
                    async move { start_watch(&lua, &ws, ".", cb).await }
                }
            })
            .unwrap();
            lua.globals().set("START_WATCH", start_fn).unwrap();
            lua.globals().set("EXEC_CB", exec_cb).unwrap();
            let handle: Table = lua
                .load(
                    r#"
                        local h
                        mare.exec.run({
                            tool = "watch",
                            sandbox = { level = "workspace-write", deny_read = { "exec_secret.txt" }, accept_partial = { "fs_deny_read" } },
                        }, function()
                            h = START_WATCH(EXEC_CB)
                        end)
                        return h
                        "#,
                )
                .eval_async()
                .await
                .unwrap();

            // Mutate `exec_secret.txt` AFTER exiting `mare.exec.run`: the watch must STILL ignore it,
            // while reporting `visible.txt`.
            std::fs::write(&exec_secret, "s2-should-be-hidden").unwrap();
            std::fs::write(&visible, "v2-updated").unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while events.borrow().is_empty() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                events.borrow().iter().any(|(ps, _)| ps.iter().any(|p| p.ends_with("visible.txt"))),
                "expected visible.txt update, got {:?}",
                *events.borrow()
            );
            assert!(
                !events.borrow().iter().any(|(ps, _)| ps.iter().any(|p| p.ends_with("exec_secret.txt"))),
                "narrower ExecCtx ceiling must persist after registration: {:?}",
                *events.borrow()
            );

            // 2. Hold an in-flight background scan across policy tightening (`deny_read = { "dyn_secret.txt" }`):
            // newly forbidden path must be neither delivered nor emitted as a `"removed"` diff.
            events.borrow_mut().clear();
            let entered = std::sync::Arc::new(tokio::sync::Notify::new());
            let release = std::sync::Arc::new(tokio::sync::Notify::new());
            lua.set_app_data(WatchScanGate {
                entered: std::sync::Arc::clone(&entered),
                release: std::sync::Arc::clone(&release),
            });
            std::fs::write(&dyn_secret, "d2-before-tighten").unwrap();
            entered.notified().await;
            lua.load(
                r#"
                    mare.proc.sandbox.set_current({
                        level = "workspace-write",
                        deny_read = { "dyn_secret.txt" },
                        accept_partial = { "fs_deny_read" },
                    })
                    "#,
            )
            .eval::<()>()
            .unwrap();
            release.notify_one();
            std::fs::write(&visible, "v3").unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while events.borrow().is_empty() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let seen_dyn = events
                .borrow()
                .iter()
                .any(|(ps, _)| ps.iter().any(|p| p.ends_with("dyn_secret.txt")));
            assert!(!seen_dyn, "newly forbidden dyn_secret.txt must not appear in diffs: {:?}", *events.borrow());
            handle.get::<Function>("stop").unwrap().call_async::<()>(()).await.unwrap();

            // 3. Truncation recovery (`true -> false`) notifies `on_change` with `truncated = false`
            // even when all kept entries below the cap remain identical.
            let trunc_dir = ws.join("trunc_sub");
            std::fs::create_dir_all(&trunc_dir).unwrap();
            // With max_entries = 3: entries kept are `[trunc_sub, a.txt, b.txt]`; `c.txt` overflows!
            std::fs::write(trunc_dir.join("a.txt"), "1").unwrap();
            std::fs::write(trunc_dir.join("b.txt"), "2").unwrap();
            std::fs::write(trunc_dir.join("c.txt"), "3").unwrap();
            let rec_events: WatchEvents = Rc::new(RefCell::new(Vec::new()));
            let rec_cb_ref = Rc::clone(&rec_events);
            let rec_cb = mare_shared::lua::reg::test_sync_fn(&lua, move |_, ev: Table| {
                let paths: Vec<String> = ev.get("changed_paths")?;
                let trunc: bool = ev.get("truncated")?;
                rec_cb_ref.borrow_mut().push((paths, trunc));
                Ok(())
            })
            .unwrap();
            lua.load("mare.proc.sandbox.set_current(false)").eval::<()>().unwrap();
            let h_trunc = start_watch_with_limit(&lua, &ws, "trunc_sub", rec_cb, 3).await.unwrap();
            assert!(h_trunc.get::<bool>("truncated").unwrap());
            let init_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            while !rec_events.borrow().iter().any(|(_, t)| *t) && tokio::time::Instant::now() < init_deadline {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(rec_events.borrow().iter().any(|(_, t)| *t));
            rec_events.borrow_mut().clear();

            // Hide overflowing `c.txt` via policy without touching directory mtimes (`changed_paths` is empty).
            lua.load(
                r#"
                    mare.proc.sandbox.set_current({
                        level = "workspace-write",
                        deny_read = { "trunc_sub/c.txt" },
                        accept_partial = { "fs_deny_read" },
                    })
                    "#,
            )
            .eval::<()>()
            .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while rec_events.borrow().is_empty() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                rec_events.borrow().iter().any(|(ps, t)| ps.is_empty() && !*t),
                "expected truncation recovery alert truncated=false with empty changed_paths, got {:?}",
                *rec_events.borrow()
            );
            h_trunc.get::<Function>("stop").unwrap().call_async::<()>(()).await.unwrap();

            // 4. Compiled matcher reuse: scanning 50 files compiles `PolicyReadMatcher` ONCE per scan.
            let perf_dir = ws.join("perf_many");
            std::fs::create_dir_all(&perf_dir).unwrap();
            for i in 0..50 {
                std::fs::write(perf_dir.join(format!("f_{i:02}.txt")), "x").unwrap();
            }
            let pol_val: mlua::Value = lua.load("{ level = 'workspace-write' }").eval().unwrap();
            let pol = ossandbox::Policy::from_lua(&lua, &pol_val, &ws).unwrap().unwrap();
            let _ = ossandbox::access::take_read_matcher_build_count();
            let snap_perf = snapshot_tree(&perf_dir, Some(&pol)).unwrap();
            let builds = ossandbox::access::take_read_matcher_build_count();
            assert_eq!(snap_perf.entries.len(), 51);
            assert_eq!(builds, 1, "snapshot_tree must compile PolicyReadMatcher once per scan, got {builds}");
        })
        .await;
}
