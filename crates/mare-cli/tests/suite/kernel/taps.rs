use super::{kernel, src};

#[tokio::test]
async fn a_full_event_log_drops_unretained_lossy_and_waits_for_required_ones() {
    tokio::task::LocalSet::new().run_until(tap_inner()).await
}

async fn tap_inner() {
    let k = kernel();
    k.set_event_log_limits(mare_kernel::EventLogLimits { capacity: 2, ..mare_kernel::EventLogLimits::default() });
    let (_handle, mut hcursor) = k.open_headless_cursor(std::sync::Arc::new(|_| {
        Some(mare_kernel::HeadlessSelection { required: true, selected: true })
    }));
    // Fill capacity 2 (`agent/notice` is Lossy, ignorable, unretained), then overflow by 3.
    for _ in 0..5 {
        k.emit("agent/notice", mlua::MultiValue::new()).await;
    }
    assert!(matches!(hcursor.try_recv().unwrap().record, mare_kernel::HeadlessRecord::Event(_)));
    assert!(matches!(hcursor.try_recv().unwrap().record, mare_kernel::HeadlessRecord::Event(_)));
    let marker = hcursor.try_recv().unwrap();
    assert!(
        matches!(marker.record, mare_kernel::HeadlessRecord::Dropped { count: 3 }),
        "expected Dropped {{ count: 3 }}, got {:?}",
        marker.record
    );

    // Fill capacity 2 again, then a Required event waits until the fixed cursor reads one.
    k.emit("agent/notice", mlua::MultiValue::new()).await;
    k.emit("agent/notice", mlua::MultiValue::new()).await;
    let k2 = k.clone();
    let done = tokio::task::spawn_local(async move { k2.emit("agent/turn-end", mlua::MultiValue::new()).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!done.is_finished(), "the producer waits while the fixed cursor holds the log full");
    assert!(hcursor.try_recv().is_some());
    done.await.unwrap();
    assert!(matches!(hcursor.try_recv().unwrap().record, mare_kernel::HeadlessRecord::Event(_)));
    let end = hcursor.try_recv().unwrap();
    let mare_kernel::HeadlessRecord::Event(ev) = end.record else { panic!("expected event") };
    assert_eq!(ev.name, "agent/turn-end");
}

#[tokio::test]
async fn a_filtered_tap_gets_only_the_events_it_wants() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let (tx, mut only) = tokio::sync::mpsc::channel(8);
            k.add_tap_filtered(tx, |e| e == "status/changed");
            let (tx, mut all) = tokio::sync::mpsc::channel(8);
            k.add_tap(tx);
            for ev in ["agent/turn-end", "status/changed", "ui/notify"] {
                k.emit(ev, mlua::MultiValue::new()).await;
            }
            let names = |rx: &mut tokio::sync::mpsc::Receiver<mare_kernel::TapEvent>| {
                std::iter::from_fn(|| rx.try_recv().ok()).map(|ev| ev.name).collect::<Vec<_>>()
            };
            assert_eq!(names(&mut only), ["status/changed"]);
            assert_eq!(names(&mut all), ["agent/turn-end", "status/changed", "ui/notify"]);
        })
        .await
}

/// Private provider hooks can contain credentials and must never reach any frontend tap.
#[tokio::test]
async fn provider_hooks_remain_internal_even_for_unfiltered_taps() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let def = k
                .load_def(&src(
                    "provider-hooks",
                    r#"return {
            name = "provider-hooks", apply = function(ctx)
                ctx:on("provider/request", function(w, next) w.rewritten = true; return next(w) end)
                ctx:on("provider/transport", function() return "handled" end)
                ctx:on("provider/event", function() mare._provider_event = true end)
            end,
        }"#,
                ))
                .unwrap();
            k.set_defs(vec![def]);
            k.start().await.unwrap();
            let (tx, mut all) = tokio::sync::mpsc::channel(16);
            k.add_tap(tx);
            let (tx, mut filtered) = tokio::sync::mpsc::channel(16);
            k.add_tap_filtered(tx, |_| true);
            let lua = k.lua();
            let wire: mlua::Value =
                lua.load(r#"return {headers = {authorization = "synthetic-secret"}}"#).eval().unwrap();
            let rewritten = k.waterfall("provider/request", wire.clone(), mlua::MultiValue::new()).await;
            assert!(rewritten.as_table().unwrap().get::<bool>("rewritten").unwrap());
            let result = k.bail("provider/transport", mlua::MultiValue::from_vec(vec![wire.clone()])).await;
            assert_eq!(result.as_string().unwrap().to_str().unwrap(), "handled");
            k.emit("provider/event", mlua::MultiValue::from_vec(vec![wire])).await;
            assert!(lua.globals().get::<mlua::Table>("mare").unwrap().get::<bool>("_provider_event").unwrap());
            k.emit("status/changed", mlua::MultiValue::new()).await;
            for rx in [&mut all, &mut filtered] {
                let events = std::iter::from_fn(|| rx.try_recv().ok()).map(|e| e.name).collect::<Vec<_>>();
                assert_eq!(events, ["status/changed"]);
            }
        })
        .await
}

#[tokio::test]
async fn ordinary_cursors_do_not_drop_or_fail_when_another_cursor_stalls() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            k.set_event_log_limits(mare_kernel::EventLogLimits {
                capacity: 2,
                ..mare_kernel::EventLogLimits::default()
            });
            let mut slow = k.open_cursor(std::sync::Arc::new(|_| Some(true)));
            let mut fast = k.open_cursor(std::sync::Arc::new(|_| Some(true)));
            k.emit_json("agent/message", serde_json::json!({"n": 1})).await;
            k.emit_json("agent/message", serde_json::json!({"n": 2})).await;
            k.emit_json("agent/message", serde_json::json!({"n": 3})).await;
            assert!(slow.failure().borrow().is_none());
            assert!(fast.failure().borrow().is_none());
            let mare_kernel::CursorRecord::Lagged { from_seq: 1, to_seq: 1 } = slow.try_recv().unwrap().unwrap() else {
                panic!("expected Lagged {{1, 1}} for stalled ordinary cursor")
            };
            let mare_kernel::CursorRecord::Event { event: e2, .. } = slow.try_recv().unwrap().unwrap() else {
                panic!()
            };
            assert_eq!(e2.payload["n"], 2);
            k.emit(
                "provider/request",
                mlua::MultiValue::from_vec(vec![
                    mare_shared::lua::json_to_lua(k.lua(), &serde_json::json!({"secret": "x"})).unwrap(),
                ]),
            )
            .await;
            assert!(fast.try_recv().unwrap().is_some());
        })
        .await;
}

#[tokio::test]
async fn reliable_tap_captures_the_filter_at_admission() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use std::sync::atomic::{AtomicBool, Ordering};
            let k = kernel();
            let selected = std::sync::Arc::new(AtomicBool::new(true));
            let filter = selected.clone();
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            let _failure =
                k.add_reliable_tap(tx, 4096, 4096, std::sync::Arc::new(move |_| Some(filter.load(Ordering::SeqCst))));
            k.emit_json("test/event", serde_json::json!({"n": 1})).await;
            selected.store(false, Ordering::SeqCst);
            k.emit_json("test/event", serde_json::json!({"n": 2})).await;
            assert!(rx.recv().await.unwrap().selected);
            assert!(!rx.recv().await.unwrap().selected);
        })
        .await;
}

#[tokio::test]
async fn headless_tap_flushes_trailing_dropped_and_respects_event_max_bytes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            k.set_event_log_limits(mare_kernel::EventLogLimits {
                capacity: 1,
                ..mare_kernel::EventLogLimits::default()
            });
            let (tap, mut rx) = k.open_headless_cursor(std::sync::Arc::new(|name| {
                Some(mare_kernel::HeadlessSelection { selected: true, required: name == "required" })
            }));
            k.emit_json("best-effort", serde_json::json!({"n": 1})).await;
            k.emit_json("best-effort", serde_json::json!({"n": 2})).await;
            let first = rx.recv().await.unwrap();
            assert!(matches!(first.record, mare_kernel::HeadlessRecord::Event(_)));
            tap.flush_lagged().await.unwrap();
            let marker = rx.recv().await.unwrap();
            let mare_kernel::HeadlessRecord::Dropped { count } = marker.record else { panic!("expected dropped") };
            assert_eq!(count, 1);

            let too_large = "x".repeat(mare_kernel::EVENT_MAX_BYTES + 1);
            let err = k
                .try_emit_json("agent/turn-end", serde_json::json!({"text": too_large}))
                .await
                .expect_err("event over 1 MiB must be refused");
            assert!(err.to_string().contains("event_too_large"), "{err}");
            assert!(rx.try_recv().is_none());
        })
        .await;
}

#[test]
fn seq_is_per_session_contiguous_and_shared_by_every_cursor() {
    use crate::common::rpc::RpcClient;
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, Write};

    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("init.lua"),
        r#"mare.setup { peer = { allow = { "events*", "events.subscribe", "events.list", "prompt" } } }"#,
    )
    .unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "hello" }, { "text": "second" }]).to_string()).unwrap();

    let mut env = BTreeMap::new();
    env.insert("MARE_HOME".into(), home.path().display().to_string());
    env.insert("MARE_FAUX_SCRIPT".into(), script.display().to_string());
    let mut rpc = RpcClient::spawn(&["--rpc", "--peer", "--model", "faux/echo", "--no-session"], &env, home.path());
    let init = rpc.call("initialize", json!({}));
    assert!(init.get("error").is_none(), "{init}");
    let _ = rpc.call("events.subscribe", json!({ "include": ["*"] }));

    let sock = home.path().join("state/peers").join(format!("{}.sock", rpc.pid()));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !sock.exists() && std::time::Instant::now() < deadline {
        // sleep-ok: bounded poll waiting for peer socket creation on disk
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let peer_stream = std::os::unix::net::UnixStream::connect(&sock).unwrap();
    peer_stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    let mut peer_writer = peer_stream.try_clone().unwrap();
    let mut peer_reader = BufReader::new(peer_stream);
    let init_req = json!({ "jsonrpc": "2.0", "id": 98, "method": "initialize", "params": {} });
    writeln!(peer_writer, "{init_req}").unwrap();
    peer_writer.flush().unwrap();
    loop {
        let mut line = String::new();
        peer_reader.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id").and_then(Value::as_u64) == Some(98) {
            assert!(v.get("error").is_none(), "peer initialize failed: {v}");
            break;
        }
    }
    let sub_req = json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "events.subscribe",
        "params": { "include": ["agent/start", "agent/end"] }
    });
    writeln!(peer_writer, "{sub_req}").unwrap();
    peer_writer.flush().unwrap();
    loop {
        let mut line = String::new();
        peer_reader.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id").and_then(Value::as_u64) == Some(99) {
            assert!(v.get("error").is_none(), "peer subscribe failed: {v}");
            break;
        }
    }

    let r1 = rpc.call("prompt", json!({ "text": "first" }));
    assert!(r1["started"].as_bool() == Some(true) || r1["turnId"].is_string(), "{r1}");
    while !rpc.events.iter().any(|e| e["type"] == "agent/end") {
        let msg = rpc.read();
        rpc.dispatch(msg);
    }

    let mut peer_events = Vec::new();
    while peer_events.len() < 2 {
        let mut line = String::new();
        peer_reader.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("method").and_then(Value::as_str) == Some("event") {
            peer_events.push(v["params"].clone());
        }
    }

    let p_start = rpc.events.iter().find(|e| e["type"] == "agent/start").unwrap().clone();
    let p_end = rpc.events.iter().find(|e| e["type"] == "agent/end").unwrap().clone();
    assert!(p_start["session_id"].is_string(), "expected snake_case session_id: {p_start}");
    assert!(p_start["session_epoch"].is_string(), "expected session_epoch: {p_start}");
    assert!(p_start["turn_id"].is_string(), "expected snake_case turn_id: {p_start}");

    let epoch_1 = p_start["session_epoch"].as_str().unwrap().to_string();
    let seqs: Vec<u64> =
        rpc.events.iter().filter(|e| e["session_epoch"] == epoch_1).map(|e| e["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "primary seq must be contiguous: {seqs:?}");

    assert_eq!(
        peer_events[0]["seq"], p_start["seq"],
        "filtered peer must share seq with primary: peer={peer_events:?} start={p_start}"
    );
    assert_eq!(peer_events[0]["session_epoch"], p_start["session_epoch"]);
    assert_eq!(
        peer_events[1]["seq"], p_end["seq"],
        "filtered peer must share seq with primary: peer={peer_events:?} end={p_end}"
    );

    rpc.events.clear();
    let _ = rpc.call("session.new", json!({}));
    while !rpc.events.iter().any(|e| e["type"] == "session/changed") {
        let msg = rpc.read();
        rpc.dispatch(msg);
    }
    let new_epoch = rpc.events.iter().find(|e| e["type"] == "session/changed").unwrap()["session_epoch"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(new_epoch, epoch_1);
    let seqs_2: Vec<u64> =
        rpc.events.iter().filter(|e| e["session_epoch"] == new_epoch).map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs_2.first().copied(), Some(1), "new epoch must restart seq at 1: {seqs_2:?}");
    let _ = rpc.call("shutdown", json!({}));
    let _ = rpc.child.wait();
}

#[tokio::test]
async fn oversized_or_unencodable_events_are_refused_without_a_seq_gap() {
    crate::common::local(async {
        let env2 = crate::common::TestEnv::new().await;
        std::fs::create_dir_all(env2.home.path().join("config/plugins")).unwrap();
        std::fs::write(
            env2.home.path().join("config/plugins/refusal_probe.lua"),
            r#"return { name = "refusal_probe", inject = { "bus" }, apply = function(ctx)
                mare._probe_emit = function(name, val)
                    return pcall(function() ctx.bus:emit(name, val) end)
                end
            end }"#,
        )
        .unwrap();
        let h2 = env2.host().user_plugins().no_session().build().await;
        let mut cursor = h2.kernel.open_cursor(std::sync::Arc::new(|name| Some(name == "agent/notice")));

        let (ok0, _): (bool, String) = h2
            .kernel
            .lua()
            .load(r#"local ok, e = mare._probe_emit("agent/notice", { level = "info", text = "first" }); return ok, tostring(e)"#)
            .eval_async()
            .await
            .unwrap();
        assert!(ok0);

        let (ok1, err1): (bool, String) = h2
            .kernel
            .lua()
            .load(r#"local ok, e = mare._probe_emit("agent/notice", { level = "info", text = string.rep("x", 1048576 + 100) }); return ok, tostring(e)"#)
            .eval_async()
            .await
            .unwrap();
        assert!(!ok1, "oversized event (> 1 MiB) must be refused to emitter, got ok");
        assert!(err1.contains("event_too_large") || err1.contains("1048576"), "{err1}");

        let (ok2, err2): (bool, String) = h2
            .kernel
            .lua()
            .load(r#"local ok, e = mare._probe_emit("agent/notice", { level = "info", bad = function() end }); return ok, tostring(e)"#)
            .eval_async()
            .await
            .unwrap();
        assert!(!ok2, "unencodable event must be refused to emitter, got ok");
        assert!(!err2.is_empty());

        let (ok3, _): (bool, String) = h2
            .kernel
            .lua()
            .load(r#"local ok, e = mare._probe_emit("agent/notice", { level = "info", text = "second" }); return ok, tostring(e)"#)
            .eval_async()
            .await
            .unwrap();
        assert!(ok3);

        let mare_kernel::CursorRecord::Event { event: first, .. } = cursor.try_recv().unwrap().unwrap() else {
            panic!("expected first notice")
        };
        let mare_kernel::CursorRecord::Event { event: second, .. } = cursor.try_recv().unwrap().unwrap() else {
            panic!("expected second notice")
        };
        assert_eq!(first.payload["text"], "first");
        assert_eq!(second.payload["text"], "second");
        assert_eq!(second.seq, first.seq + 1, "refused events must not allocate seq");
        h2.shutdown().await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn headless_stream_fails_when_a_required_event_waits_over_the_limit() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            k.set_event_log_limits(mare_kernel::EventLogLimits {
                capacity: 1,
                ..mare_kernel::EventLogLimits::default()
            });
            let (tap, _hcursor) = k.open_headless_cursor(std::sync::Arc::new(|e| match e {
                "agent/turn-end" => Some(mare_kernel::HeadlessSelection { required: true, selected: true }),
                "agent/stream" => Some(mare_kernel::HeadlessSelection { required: false, selected: true }),
                _ => None,
            }));
            let failure = tap.failure.clone();
            k.emit_json("agent/turn-end", serde_json::json!({ "n": 1 })).await;
            // Lossy event while full must NOT block and must NOT fail the stream.
            k.emit_json("agent/stream", serde_json::json!({ "n": 2 })).await;
            assert!(failure.borrow().is_none());

            let k2 = k.clone();
            let prod = tokio::task::spawn_local(async move {
                k2.emit_json("agent/turn-end", serde_json::json!({ "n": 3 })).await;
            });
            tokio::task::yield_now().await;
            tokio::time::advance(std::time::Duration::from_secs(6)).await;
            tokio::task::yield_now().await;
            assert!(failure.borrow().is_some(), "stalled headless stream must fail once required event waits > 5s");
            prod.await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn evicted_cursor_gets_lagged_with_seq_range() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            k.set_event_log_limits(mare_kernel::EventLogLimits {
                capacity: 2,
                ..mare_kernel::EventLogLimits::default()
            });
            let mut cursor = k.open_cursor(std::sync::Arc::new(|_| Some(true)));
            let failure = cursor.failure();
            for i in 1..=5 {
                k.emit_json("agent/notice", serde_json::json!({ "level": "info", "text": format!("{i}") })).await;
            }
            assert!(
                failure.borrow().is_none(),
                "ordinary cursor must not fail/disconnect on eviction; got {:?}",
                *failure.borrow()
            );
            let lag = cursor.try_recv().unwrap().expect("expected Lagged marker");
            assert!(
                matches!(lag, mare_kernel::CursorRecord::Lagged { from_seq: 1, to_seq: 3 }),
                "expected Lagged {{ from_seq: 1, to_seq: 3 }}, got {lag:?}"
            );
            let e4 = cursor.try_recv().unwrap().expect("expected entry 4");
            assert!(matches!(e4, mare_kernel::CursorRecord::Event { event, .. } if event.seq == 4));
            let e5 = cursor.try_recv().unwrap().expect("expected entry 5");
            assert!(matches!(e5, mare_kernel::CursorRecord::Event { event, .. } if event.seq == 5));
        })
        .await;
}
