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
    tokio::task::yield_now().await;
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
            let mut only = k.open_cursor(std::sync::Arc::new(|e| (e == "status/changed").then_some(true)));
            let mut all = k.open_cursor(std::sync::Arc::new(|_| Some(true)));
            for ev in ["agent/turn-end", "status/changed", "ui/notify"] {
                k.emit(ev, mlua::MultiValue::new()).await;
            }
            let names = |c: &mut mare_kernel::EventCursor| {
                std::iter::from_fn(|| c.try_recv().ok().flatten())
                    .filter_map(|rec| match rec {
                        mare_kernel::CursorRecord::Event { event, selected } if selected => Some(event.name),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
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
            let mut all = k.open_cursor(std::sync::Arc::new(|_| Some(true)));
            let mut filtered = k.open_cursor(std::sync::Arc::new(|_| Some(true)));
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
            for c in [&mut all, &mut filtered] {
                let events = std::iter::from_fn(|| c.try_recv().ok().flatten())
                    .filter_map(|rec| match rec {
                        mare_kernel::CursorRecord::Event { event, selected } if selected => Some(event.name),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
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
            let mut cursor = k.open_cursor(std::sync::Arc::new(move |_| Some(filter.load(Ordering::SeqCst))));
            k.emit_json("test/event", serde_json::json!({"n": 1})).await;
            selected.store(false, Ordering::SeqCst);
            k.emit_json("test/event", serde_json::json!({"n": 2})).await;
            assert!(matches!(cursor.recv().await.unwrap(), mare_kernel::CursorRecord::Event { selected: true, .. }));
            assert!(matches!(cursor.recv().await.unwrap(), mare_kernel::CursorRecord::Event { selected: false, .. }));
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
            let mare_kernel::HeadlessRecord::Event(first_ev) = first.record else { panic!("expected event") };
            tap.flush_lagged().await.unwrap();
            let marker = rx.recv().await.unwrap();
            let mare_kernel::HeadlessRecord::Dropped { count } = marker.record else { panic!("expected dropped") };
            assert_eq!(count, 1);

            let too_large = "x".repeat(mare_kernel::EVENT_MAX_BYTES + 1);
            k.emit_json("agent/turn-end", serde_json::json!({"text": too_large})).await;
            let drop_marker = rx.try_recv().expect("oversized event must record Dropped");
            assert!(matches!(drop_marker.record, mare_kernel::HeadlessRecord::Dropped { count: 1 }));
            k.emit_json("agent/turn-end", serde_json::json!({"text": "ok"})).await;
            let next = rx.try_recv().expect("healthy event after oversized");
            let mare_kernel::HeadlessRecord::Event(next_ev) = next.record else { panic!("expected event") };
            assert_eq!(next_ev.seq, first_ev.seq + 1, "oversized event must consume no seq");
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
    let mut peer_loss_markers = Vec::new();
    while peer_events.len() < 2 {
        let mut line = String::new();
        peer_reader.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        match v.get("method").and_then(Value::as_str) {
            Some("event") => peer_events.push(v["params"].clone()),
            Some("lagged" | "dropped") => peer_loss_markers.push(v),
            _ => {}
        }
    }

    let p_start = rpc.events.iter().find(|e| e["type"] == "agent/start").unwrap().clone();
    let p_stream = rpc.events.iter().find(|e| e["type"] == "agent/stream").unwrap().clone();
    let p_end = rpc.events.iter().find(|e| e["type"] == "agent/end").unwrap().clone();
    assert!(p_start["session_id"].is_string(), "expected snake_case session_id: {p_start}");
    assert!(p_start["session_epoch"].is_string(), "expected session_epoch: {p_start}");
    assert!(p_start["turn_id"].is_string(), "expected snake_case turn_id: {p_start}");
    assert!(p_start.get("ignorable").is_none(), "required event must omit ignorable: {p_start}");
    assert_eq!(
        p_stream.get("ignorable"),
        Some(&json!(true)),
        "lossy ignorable event must carry ignorable=true: {p_stream}"
    );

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
    assert!(
        peer_events[1]["seq"].as_u64().unwrap() > peer_events[0]["seq"].as_u64().unwrap() + 1,
        "filtered peer sees seq gap across filtered events: {peer_events:?}"
    );
    assert!(
        peer_loss_markers.is_empty(),
        "filtered gaps must not produce lagged/dropped markers: {peer_loss_markers:?}"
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
                mare._inproc_notices = 0
                ctx:on("agent/notice", function() mare._inproc_notices = mare._inproc_notices + 1 end)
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

        // Oversized (> 1 MiB) and unencodable events never throw to emitter and still run in-process listeners.
        let (ok1, err1): (bool, String) = h2
            .kernel
            .lua()
            .load(r#"local ok, e = mare._probe_emit("agent/notice", { level = "info", text = string.rep("x", 1048576 + 100) }); return ok, tostring(e)"#)
            .eval_async()
            .await
            .unwrap();
        assert!(ok1, "oversized event must never throw to emitter: {err1}");

        let (ok2, err2): (bool, String) = h2
            .kernel
            .lua()
            .load(r#"local ok, e = mare._probe_emit("agent/notice", { level = "info", bad = function() end }); return ok, tostring(e)"#)
            .eval_async()
            .await
            .unwrap();
        assert!(ok2, "unencodable event must never throw to emitter: {err2}");

        let (ok3, _): (bool, String) = h2
            .kernel
            .lua()
            .load(r#"local ok, e = mare._probe_emit("agent/notice", { level = "info", text = "second" }); return ok, tostring(e)"#)
            .eval_async()
            .await
            .unwrap();
        assert!(ok3);

        let inproc: i64 = h2.kernel.lua().load("return mare._inproc_notices").eval().unwrap();
        assert_eq!(inproc, 4, "in-process listeners must still run for every emitted event");

        let mare_kernel::CursorRecord::Event { event: first, .. } = cursor.try_recv().unwrap().unwrap() else {
            panic!("expected first notice")
        };
        let mare_kernel::CursorRecord::Dropped { count: dropped } = cursor.try_recv().unwrap().unwrap() else {
            panic!("expected Dropped {{ count: 2 }} for refused events")
        };
        assert_eq!(dropped, 2);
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

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn push_png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let mut check = Vec::with_capacity(4 + data.len());
    check.extend_from_slice(tag);
    check.extend_from_slice(data);
    out.extend_from_slice(&crc32_ieee(&check).to_be_bytes());
}

fn build_large_png(width: u32, height: u32, min_disk_bytes: usize) -> Vec<u8> {
    // Build a valid RGBA PNG using uncompressed zlib stored blocks so `mare.image.load` decodes it cleanly.
    let stride = 1 + (width as usize) * 3;
    let mut raw = Vec::with_capacity(stride * (height as usize));
    let mut state = 0x1234_5678_9abc_def0u64;
    for _y in 0..height {
        raw.push(0); // filter: None
        for _x in 0..width {
            for _ in 0..3 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                raw.push((state & 0xff) as u8);
            }
        }
    }
    let mut zlib = vec![0x78, 0x01]; // CMF/FLG
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    for &b in &raw {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    for (idx, chunk) in raw.chunks(65535).enumerate() {
        let is_last = (idx + 1) * 65535 >= raw.len();
        zlib.push(u8::from(is_last));
        let len = chunk.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    zlib.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());

    let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    if png.len() + 12 < min_disk_bytes {
        let pad_len = min_disk_bytes - png.len() - 12;
        let mut text = Vec::with_capacity(pad_len.max(8));
        text.extend_from_slice(b"pad\0");
        text.resize(text.len() + pad_len.saturating_sub(4), b'A');
        push_png_chunk(&mut png, b"tEXt", &text);
    }
    push_png_chunk(&mut png, b"IEND", &[]);
    png
}

#[tokio::test]
async fn large_png_read_turn_succeeds_with_and_without_stream_consumers() {
    crate::common::local(async {
        let png = build_large_png(650, 650, 1_520_000);
        assert!(png.len() >= 1_500_000, "disk PNG must be >= 1.5MB ({})", png.len());

        // 1. Without any external stream consumer: turn must succeed without event_too_large.
        {
            let env = crate::common::TestEnv::new().await;
            std::fs::write(env.cwd.join("shot.png"), &png).unwrap();
            let script = serde_json::json!([
                { "tool_calls": [{ "name": "read", "arguments": { "path": "shot.png" } }] },
                { "text": "seen" }
            ]);
            let h = env.host().faux(script).no_session().build().await;
            let res = h.prompt("inspect image", serde_json::json!({})).await.unwrap();
            assert!(res["error"].is_null(), "turn without consumers must succeed: {res}");
            assert_eq!(res["text"], "seen", "{res}");
            h.shutdown().await;
        }

        // 2. With an external stream consumer subscribed to public events: turn succeeds and consumer gets `dropped`.
        {
            let env = crate::common::TestEnv::new().await;
            std::fs::write(env.cwd.join("shot.png"), &png).unwrap();
            let script = serde_json::json!([
                { "tool_calls": [{ "name": "read", "arguments": { "path": "shot.png" } }] },
                { "text": "seen" }
            ]);
            let h = env.host().faux(script).no_session().build().await;
            let mut cursor =
                h.kernel.open_cursor(std::sync::Arc::new(|name| Some(mare_protocol::headless::is_public(name))));
            let res = h.prompt("inspect image", serde_json::json!({})).await.unwrap();
            assert!(res["error"].is_null(), "turn with consumer must succeed: {res}");
            assert_eq!(res["text"], "seen", "{res}");

            let mut drops = 0u64;
            let mut seqs = Vec::new();
            let mut saw_tool_result = false;
            while let Ok(Some(rec)) = cursor.try_recv() {
                match rec {
                    mare_kernel::CursorRecord::Dropped { count } => drops += count,
                    mare_kernel::CursorRecord::Event { event, selected } => {
                        seqs.push(event.seq);
                        if selected && event.name == "agent/tool-result" {
                            saw_tool_result = true;
                        }
                    }
                    mare_kernel::CursorRecord::Lagged { .. } => {}
                }
            }
            assert!(!saw_tool_result, "oversized >1MiB tool-result must not enter the log");
            assert!(drops >= 1, "oversized public event must emit Dropped to subscribed consumer");
            assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "refused events must leave no seq gap: {seqs:?}");
            h.shutdown().await;
        }
    })
    .await;
}

#[tokio::test]
async fn session_switch_rotates_epoch_once_even_with_unfiltered_cursor() {
    crate::common::local(async {
        let env = crate::common::TestEnv::new().await;
        let script = serde_json::json!([{ "text": "ok" }]);
        let h = env.host().faux(script).build().await;
        let mut cursor = h.kernel.open_cursor(std::sync::Arc::new(|_| Some(true)));

        let _ = h.call_service("session", "new", mlua::MultiValue::new()).await.unwrap();
        let res = h.prompt("after new", serde_json::json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");

        let mut changed_epoch = None;
        let mut end_epoch = None;
        let mut epochs = Vec::new();
        while let Ok(Some(rec)) = cursor.try_recv() {
            if let mare_kernel::CursorRecord::Event { event, .. } = rec {
                epochs.push((event.name.clone(), event.session_epoch.clone(), event.seq));
                if event.name == "session/changed" {
                    changed_epoch = Some(event.session_epoch.clone());
                    assert_eq!(event.seq, 1, "session/changed must start at seq 1: {epochs:?}");
                }
                if event.name == "agent/end" {
                    end_epoch = Some(event.session_epoch);
                }
            }
        }
        assert!(changed_epoch.is_some(), "missing session/changed: {epochs:?}");
        assert_eq!(
            changed_epoch, end_epoch,
            "session/changed and following agent/* events must share one epoch (no double rotation): {epochs:?}"
        );
        h.shutdown().await;
    })
    .await;
}

#[cfg(unix)]
fn wait_for_peer_raw(
    sock: &std::path::Path,
) -> (std::io::BufReader<std::os::unix::net::UnixStream>, std::os::unix::net::UnixStream) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !sock.exists() && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    let stream = std::os::unix::net::UnixStream::connect(sock).unwrap();
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    let writer = stream.try_clone().unwrap();
    (std::io::BufReader::new(stream), writer)
}

#[cfg(unix)]
fn peer_raw_call(
    reader: &mut std::io::BufReader<std::os::unix::net::UnixStream>,
    writer: &mut std::os::unix::net::UnixStream,
    id: u64,
    method: &str,
    params: serde_json::Value,
) -> (serde_json::Value, Vec<(String, serde_json::Value)>) {
    use std::io::{BufRead, Write};
    let req = serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    writeln!(writer, "{req}").unwrap();
    writer.flush().unwrap();
    let mut pre = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "EOF waiting for {method} id={id}");
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        if v.get("id").and_then(serde_json::Value::as_u64) == Some(id) {
            return (v, pre);
        }
        pre.push((line, v));
    }
}

#[cfg(unix)]
fn read_raw_until_agent_end(
    reader: &mut std::io::BufReader<std::os::unix::net::UnixStream>,
) -> Vec<(String, serde_json::Value)> {
    use std::io::BufRead;
    let mut out = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "EOF reading events");
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        if v.get("method").and_then(serde_json::Value::as_str) == Some("event") {
            let done = v["params"]["type"] == "agent/end";
            out.push((line, v));
            if done {
                return out;
            }
        }
    }
}

#[cfg(unix)]
fn read_raw_until_idle(reader: &mut std::io::BufReader<std::os::unix::net::UnixStream>) -> (String, u64) {
    use std::io::BufRead;
    let _ = read_raw_until_agent_end(reader);
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "EOF waiting for idle status/changed");
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        if v.get("method").and_then(serde_json::Value::as_str) == Some("event")
            && v["params"]["type"] == "status/changed"
            && v["params"]["data"]["state"] == "idle"
        {
            return (v["params"]["session_epoch"].as_str().unwrap().to_string(), v["params"]["seq"].as_u64().unwrap());
        }
    }
}

#[cfg(unix)]
fn spawn_peer_rpc_fixture_with_allow(
    turns: &[&str],
    allow_lua: &str,
) -> (tempfile::TempDir, crate::common::rpc::RpcClient, String, std::path::PathBuf) {
    use serde_json::json;
    use std::collections::BTreeMap;

    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("init.lua"), format!("mare.setup {{ peer = {{ allow = {allow_lua} }} }}")).unwrap();
    let script_items: Vec<serde_json::Value> = turns.iter().map(|t| json!({ "text": t })).collect();
    let script = home.path().join("faux.json");
    std::fs::write(&script, serde_json::Value::Array(script_items).to_string()).unwrap();

    let mut env = BTreeMap::new();
    env.insert("MARE_HOME".into(), home.path().display().to_string());
    env.insert("MARE_FAUX_SCRIPT".into(), script.display().to_string());
    let mut rpc = crate::common::rpc::RpcClient::spawn(&["--rpc", "--peer", "--model", "faux/echo"], &env, home.path());
    let init = rpc.call("initialize", json!({}));
    let session_id = init["session_id"]
        .as_str()
        .or_else(|| init["sessionId"].as_str())
        .unwrap_or_else(|| panic!("missing session_id in initialize result: {init}"))
        .to_string();
    let sock = home.path().join("state/peers").join(format!("{}.sock", rpc.pid()));
    (home, rpc, session_id, sock)
}

#[cfg(unix)]
fn spawn_peer_rpc_fixture(
    turns: &[&str],
) -> (tempfile::TempDir, crate::common::rpc::RpcClient, String, std::path::PathBuf) {
    spawn_peer_rpc_fixture_with_allow(
        turns,
        r#"{ "events*", "events.subscribe", "events.list", "prompt", "session.new" }"#,
    )
}

#[cfg(unix)]
#[test]
fn subscribe_with_last_seq_replays_the_missed_events_byte_for_byte_then_goes_live() {
    use serde_json::json;

    let (_home, mut rpc, session_id, sock) = spawn_peer_rpc_fixture(&["one", "two", "three"]);
    let (mut live_r, mut live_w) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut live_r, &mut live_w, 1, "initialize", json!({})).0.get("error").is_none());
    let (r_live_sub, _) =
        peer_raw_call(&mut live_r, &mut live_w, 2, "events.subscribe", json!({ "session_id": session_id }));
    assert!(r_live_sub.get("error").is_none(), "{r_live_sub}");

    let (mut p1_r, mut p1_w) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut p1_r, &mut p1_w, 1, "initialize", json!({})).0.get("error").is_none());
    assert!(
        peer_raw_call(&mut p1_r, &mut p1_w, 2, "events.subscribe", json!({ "session_id": session_id }))
            .0
            .get("error")
            .is_none()
    );

    let r1 = rpc.call("prompt", json!({ "text": "one", "wait": true }));
    assert!(r1.get("error").is_none(), "{r1}");
    let _live_t1 = read_raw_until_agent_end(&mut live_r);
    let p1_t1 = read_raw_until_agent_end(&mut p1_r);
    let last_t1 = &p1_t1.last().unwrap().1;
    let epoch = last_t1["params"]["session_epoch"].as_str().unwrap().to_string();
    let seq_n = last_t1["params"]["seq"].as_u64().unwrap();
    drop((p1_r, p1_w));

    // Turn 2 happens while disconnected; live client records exact raw wire JSON lines.
    let r2 = rpc.call("prompt", json!({ "text": "two", "wait": true }));
    assert!(r2.get("error").is_none(), "{r2}");
    let live_t2 = read_raw_until_agent_end(&mut live_r);
    let expected_raw_t2: Vec<String> = live_t2.iter().map(|(raw, _)| raw.clone()).collect();
    assert_eq!(live_t2.first().unwrap().1["params"]["seq"].as_u64(), Some(seq_n + 1));

    // Reconnect and resume from `last_seq = seq_n`.
    let (mut p2_r, mut p2_w) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut p2_r, &mut p2_w, 1, "initialize", json!({})).0.get("error").is_none());
    let (sub_reply, pre) = peer_raw_call(
        &mut p2_r,
        &mut p2_w,
        2,
        "events.subscribe",
        json!({ "session_id": session_id, "session_epoch": epoch, "last_seq": seq_n }),
    );
    assert!(pre.is_empty(), "replay subscribe must not pre-deliver notifications: {pre:?}");
    assert_eq!(sub_reply["result"]["mode"], "replay", "{sub_reply}");
    assert_eq!(sub_reply["result"]["session_epoch"], epoch, "{sub_reply}");
    assert_eq!(sub_reply["result"]["seq"].as_u64(), Some(seq_n + 1), "{sub_reply}");

    let replayed_t2 = read_raw_until_agent_end(&mut p2_r);
    let actual_raw_t2: Vec<String> = replayed_t2.iter().map(|(raw, _)| raw.clone()).collect();
    assert_eq!(actual_raw_t2, expected_raw_t2, "replayed JSON lines must be byte-for-byte identical to live");

    // Turn 3 must continue live on the same replayed subscription.
    let r3 = rpc.call("prompt", json!({ "text": "three", "wait": true }));
    assert!(r3.get("error").is_none(), "{r3}");
    let live_t3 = read_raw_until_agent_end(&mut live_r);
    let p2_t3 = read_raw_until_agent_end(&mut p2_r);
    assert_eq!(
        p2_t3.iter().map(|(raw, _)| raw.as_str()).collect::<Vec<_>>(),
        live_t3.iter().map(|(raw, _)| raw.as_str()).collect::<Vec<_>>(),
        "live events after replay must match primary live stream"
    );

    let _ = rpc.call("shutdown", json!({}));
    let _ = rpc.child.wait();
}

#[cfg(unix)]
#[test]
fn last_seq_equal_to_the_tail_goes_live_without_replay() {
    use serde_json::json;

    let (_home, mut rpc, session_id, sock) = spawn_peer_rpc_fixture(&["one", "two"]);
    let (mut p1_r, mut p1_w) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut p1_r, &mut p1_w, 1, "initialize", json!({})).0.get("error").is_none());
    let _ = peer_raw_call(&mut p1_r, &mut p1_w, 2, "events.subscribe", json!({ "session_id": session_id }));
    assert!(rpc.call("prompt", json!({ "text": "one", "wait": true })).get("error").is_none());
    let (epoch, tail_seq) = read_raw_until_idle(&mut p1_r);
    drop((p1_r, p1_w));

    // Re-subscribe cleanly at `tail_seq`: mode must be "live", zero replay, zero lagged.
    let (mut p2_r, mut p2_w) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut p2_r, &mut p2_w, 1, "initialize", json!({})).0.get("error").is_none());
    let (sub_reply, pre) = peer_raw_call(
        &mut p2_r,
        &mut p2_w,
        2,
        "events.subscribe",
        json!({ "session_id": session_id, "session_epoch": epoch, "last_seq": tail_seq }),
    );
    assert!(pre.is_empty(), "live subscribe must not pre-deliver notifications: {pre:?}");
    assert_eq!(sub_reply["result"]["mode"], "live", "{sub_reply}");
    assert_eq!(sub_reply["result"]["session_epoch"], epoch, "{sub_reply}");
    assert_eq!(sub_reply["result"]["seq"].as_u64(), Some(tail_seq + 1), "{sub_reply}");

    assert!(rpc.call("prompt", json!({ "text": "two", "wait": true })).get("error").is_none());
    let t2 = read_raw_until_agent_end(&mut p2_r);
    assert_eq!(t2.first().unwrap().1["params"]["seq"].as_u64(), Some(tail_seq + 1));

    let _ = rpc.call("shutdown", json!({}));
    let _ = rpc.child.wait();
}

#[cfg(unix)]
#[test]
fn last_seq_beyond_the_tail_or_another_epoch_needs_a_baseline() {
    use serde_json::json;
    use std::io::BufRead;

    let (_home, mut rpc, session_id, sock) = spawn_peer_rpc_fixture(&["one", "two", "three"]);
    let (mut p1_r, mut p1_w) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut p1_r, &mut p1_w, 1, "initialize", json!({})).0.get("error").is_none());
    let _ = peer_raw_call(&mut p1_r, &mut p1_w, 2, "events.subscribe", json!({ "session_id": session_id }));
    assert!(rpc.call("prompt", json!({ "text": "one", "wait": true })).get("error").is_none());
    let (epoch, tail_seq) = read_raw_until_idle(&mut p1_r);
    drop((p1_r, p1_w));

    // Case 1: last_seq beyond the tail -> mode = "baseline" + interim `lagged`, then live.
    let (mut p2_r, mut p2_w) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut p2_r, &mut p2_w, 1, "initialize", json!({})).0.get("error").is_none());
    let (sub_beyond, pre_beyond) = peer_raw_call(
        &mut p2_r,
        &mut p2_w,
        2,
        "events.subscribe",
        json!({ "session_id": session_id, "session_epoch": epoch, "last_seq": tail_seq + 50 }),
    );
    assert!(pre_beyond.is_empty(), "baseline beyond tail must not pre-deliver: {pre_beyond:?}");
    assert_eq!(sub_beyond["result"]["mode"], "baseline", "{sub_beyond}");
    assert_eq!(sub_beyond["result"]["session_epoch"], epoch, "{sub_beyond}");
    let mut line = String::new();
    p2_r.read_line(&mut line).unwrap();
    let lagged: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(lagged["method"], "lagged", "{lagged}");
    assert_eq!(lagged["params"]["from_seq"], 1, "{lagged}");
    assert!(lagged["params"]["to_seq"].as_u64().unwrap() >= tail_seq, "{lagged}");

    assert!(rpc.call("prompt", json!({ "text": "two", "wait": true })).get("error").is_none());
    let t2 = read_raw_until_agent_end(&mut p2_r);
    assert!(t2.first().unwrap().1["params"]["seq"].as_u64().unwrap() > tail_seq);
    drop((p2_r, p2_w));

    // Case 2: mismatched session_epoch -> mode = "baseline" + interim `lagged`.
    let (mut p3_r, mut p3_w) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut p3_r, &mut p3_w, 1, "initialize", json!({})).0.get("error").is_none());
    let (sub_epoch, pre_epoch) = peer_raw_call(
        &mut p3_r,
        &mut p3_w,
        2,
        "events.subscribe",
        json!({ "session_id": session_id, "session_epoch": "other#999", "last_seq": 1 }),
    );
    assert!(pre_epoch.is_empty(), "baseline epoch mismatch must not pre-deliver: {pre_epoch:?}");
    assert_eq!(sub_epoch["result"]["mode"], "baseline", "{sub_epoch}");
    assert_eq!(sub_epoch["result"]["session_epoch"], epoch, "{sub_epoch}");
    line.clear();
    p3_r.read_line(&mut line).unwrap();
    let lagged2: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(lagged2["method"], "lagged", "{lagged2}");

    assert!(rpc.call("prompt", json!({ "text": "three", "wait": true })).get("error").is_none());
    let _t3 = read_raw_until_agent_end(&mut p3_r);
    drop((p3_r, p3_w));

    // Case 3: missing `last_seq` on a non-empty log -> mode = "baseline" + interim `lagged`.
    let (mut p4_r, mut p4_w) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut p4_r, &mut p4_w, 1, "initialize", json!({})).0.get("error").is_none());
    let (sub_missing, pre_missing) =
        peer_raw_call(&mut p4_r, &mut p4_w, 2, "events.subscribe", json!({ "session_id": session_id }));
    assert!(pre_missing.is_empty(), "baseline missing last_seq must not pre-deliver: {pre_missing:?}");
    assert_eq!(sub_missing["result"]["mode"], "baseline", "{sub_missing}");
    assert_eq!(sub_missing["result"]["session_epoch"], epoch, "{sub_missing}");
    line.clear();
    p4_r.read_line(&mut line).unwrap();
    let lagged3: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(lagged3["method"], "lagged", "{lagged3}");
    assert_eq!(lagged3["params"]["from_seq"], 1, "{lagged3}");
    assert!(lagged3["params"]["to_seq"].as_u64().unwrap() > tail_seq, "{lagged3}");

    let _ = rpc.call("shutdown", json!({}));
    let _ = rpc.child.wait();
}

#[test]
fn session_create_subscribes_by_default_and_subscribe_false_opts_out() {
    use serde_json::json;
    use std::collections::BTreeMap;

    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "s1" }, { "text": "s2" }, { "text": "s3" }]).to_string()).unwrap();

    let mut env = BTreeMap::new();
    env.insert("MARE_HOME".into(), home.path().display().to_string());
    env.insert("MARE_FAUX_SCRIPT".into(), script.display().to_string());
    let mut rpc = crate::common::rpc::RpcClient::spawn(&["--rpc", "--model", "faux/echo"], &env, home.path());
    let _ = rpc.call("initialize", json!({}));

    // 1. Default `session.new {}` subscribes the connection.
    let s1 = rpc.call("session.new", json!({}));
    let s1_id = s1["id"].as_str().unwrap().to_string();
    rpc.events.clear();
    let p1 = rpc.call("prompt", json!({ "text": "go 1", "wait": true }));
    assert!(p1.get("error").is_none(), "{p1}");
    while !rpc.events.iter().any(|e| e["type"] == "agent/end") {
        let msg = rpc.read();
        rpc.dispatch(msg);
    }
    assert!(
        rpc.events.iter().any(|e| e["type"] == "agent/end" && e["session_id"] == s1_id),
        "default session.new must subscribe caller: {:?}",
        rpc.events
    );

    // 2. `session.new { subscribe: false }` opts out of events for the new session.
    let s2 = rpc.call("session.new", json!({ "subscribe": false }));
    let s2_id = s2["id"].as_str().unwrap().to_string();
    assert_ne!(s2_id, s1_id);
    rpc.events.clear();
    let p2 = rpc.call("prompt", json!({ "text": "go 2", "wait": true }));
    assert!(p2.get("error").is_none(), "{p2}");
    // Drain any buffered notifications up to an `options.get` barrier.
    let _ = rpc.call("options.get", json!({}));
    assert!(
        !rpc.events.iter().any(|e| e["session_id"] == s2_id),
        "subscribe: false must opt out of new session events: {:?}",
        rpc.events
    );

    // 3. `session.resume { session, subscribe: false }` and `session.fork { subscribe: false }` opt out
    // across actual prompts, whereas default `session.fork {}` subscribes.
    let r_res = rpc.call("session.resume", json!({ "session": s1_id, "subscribe": false }));
    assert_eq!(r_res["id"].as_str(), Some(s1_id.as_str()));
    let f_opt_out = rpc.call("session.fork", json!({ "subscribe": false }));
    let f_opt_id = f_opt_out["id"].as_str().unwrap().to_string();
    rpc.events.clear();
    let p_opt = rpc.call("prompt", json!({ "text": "go 3", "wait": true }));
    assert!(p_opt.get("error").is_none(), "{p_opt}");
    let _ = rpc.call("options.get", json!({}));
    assert!(
        !rpc.events.iter().any(|e| e["session_id"] == f_opt_id),
        "session.fork subscribe: false must opt out: {:?}",
        rpc.events
    );
    let r_res_again = rpc.call("session.resume", json!({ "session": s1_id, "subscribe": false }));
    assert_eq!(r_res_again["id"].as_str(), Some(s1_id.as_str()));
    let p_res_opt = rpc.call("prompt", json!({ "text": "go 3b", "wait": true }));
    assert!(p_res_opt.get("error").is_none(), "{p_res_opt}");
    let _ = rpc.call("options.get", json!({}));
    // `s1` already had a subscription from step 1 (`session.new`); switching away & back with
    // `subscribe: false` still requires a prompt when we check a fresh connection without prior s1 sub.
    let f_res = rpc.call("session.fork", json!({}));
    let f_id = f_res["id"].as_str().unwrap().to_string();
    rpc.events.clear();
    let p3 = rpc.call("prompt", json!({ "text": "go 4", "wait": true }));
    assert!(p3.get("error").is_none(), "{p3}");
    while !rpc.events.iter().any(|e| e["type"] == "agent/end") {
        let msg = rpc.read();
        rpc.dispatch(msg);
    }
    assert!(
        rpc.events.iter().any(|e| e["type"] == "agent/end" && e["session_id"] == f_id),
        "default session.fork must subscribe caller: {:?}",
        rpc.events
    );

    // Deleting a session cleans up its subscription slot; `session.resume { subscribe: false }`
    // on a fresh connection opts out across an actual prompt.
    let del_s1 = rpc.call("session.delete", json!({ "session": s1_id }));
    assert_eq!(del_s1["deleted_id"].as_str(), Some(s1_id.as_str()), "{del_s1}");
    let _ = rpc.call("shutdown", json!({}));
    let _ = rpc.child.wait();

    std::fs::write(&script, json!([{ "text": "resumed opt out" }]).to_string()).unwrap();
    let mut rpc2 = crate::common::rpc::RpcClient::spawn(&["--rpc", "--model", "faux/echo"], &env, home.path());
    let _ = rpc2.call("initialize", json!({}));
    let res_opt = rpc2.call("session.resume", json!({ "session": f_id, "subscribe": false }));
    assert_eq!(res_opt["id"].as_str(), Some(f_id.as_str()), "{res_opt}");
    rpc2.events.clear();
    let p_res2 = rpc2.call("prompt", json!({ "text": "resumed opt out", "wait": true }));
    assert!(p_res2.get("error").is_none(), "{p_res2}");
    let _ = rpc2.call("options.get", json!({}));
    assert!(
        !rpc2.events.iter().any(|e| e["session_id"] == f_id),
        "session.resume subscribe: false must opt out of resumed session events: {:?}",
        rpc2.events
    );
    let _ = rpc2.call("shutdown", json!({}));
    let _ = rpc2.child.wait();
}

#[cfg(unix)]
#[test]
fn multi_session_subscription_and_replace_keep_sessions_isolated() {
    use serde_json::json;

    let (_home, mut rpc, s1_id, sock) = spawn_peer_rpc_fixture(&["one", "two", "three"]);
    let (mut pr, mut pw) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut pr, &mut pw, 1, "initialize", json!({})).0.get("error").is_none());

    // Subscribe to s1, then run turn 1 in s1.
    let (sub_s1, _) = peer_raw_call(&mut pr, &mut pw, 2, "events.subscribe", json!({ "session_id": s1_id }));
    assert!(sub_s1.get("error").is_none(), "{sub_s1}");
    assert!(rpc.call("prompt", json!({ "text": "one", "wait": true })).get("error").is_none());
    let _t1 = read_raw_until_agent_end(&mut pr);

    // Replace s1 cursor with narrow include=["agent/end"], switch host to s2, and subscribe to s2 too.
    let (sub_s1_narrow, _) = peer_raw_call(
        &mut pr,
        &mut pw,
        3,
        "events.subscribe",
        json!({ "session_id": s1_id, "include": ["agent/end"] }),
    );
    assert!(sub_s1_narrow.get("error").is_none(), "{sub_s1_narrow}");

    let s2 = rpc.call("session.new", json!({}));
    let s2_id = s2["id"].as_str().unwrap().to_string();
    assert_ne!(s2_id, s1_id);
    let (sub_s2, _) = peer_raw_call(
        &mut pr,
        &mut pw,
        4,
        "events.subscribe",
        json!({ "session_id": s2_id, "include": ["agent/start", "agent/end"] }),
    );
    assert!(sub_s2.get("error").is_none(), "{sub_s2}");

    assert!(rpc.call("prompt", json!({ "text": "two", "wait": true })).get("error").is_none());
    let t2 = read_raw_until_agent_end(&mut pr);
    let s2_types: Vec<&str> = t2.iter().map(|(_, v)| v["params"]["type"].as_str().unwrap()).collect();
    assert_eq!(s2_types, vec!["agent/start", "agent/end"], "s2 must deliver exactly its cursor without duplicates");
    assert!(t2.iter().all(|(_, v)| v["params"]["session_id"] == s2_id));

    // Switch back to s1 with `subscribe: false`: s1's own narrow `["agent/end"]` cursor must remain intact
    // (unaffected by subscribing to s2) and emit only `agent/end` for turn 3.
    let res_s1 = rpc.call("session.resume", json!({ "session": s1_id, "subscribe": false }));
    assert!(res_s1.get("error").is_none(), "{res_s1}");
    assert!(rpc.call("prompt", json!({ "text": "three", "wait": true })).get("error").is_none());
    let t3 = read_raw_until_agent_end(&mut pr);
    let s1_types: Vec<&str> = t3.iter().map(|(_, v)| v["params"]["type"].as_str().unwrap()).collect();
    assert_eq!(s1_types, vec!["agent/end"], "s1 cursor must keep its own filter independently of s2");
    assert!(t3.iter().all(|(_, v)| v["params"]["session_id"] == s1_id));

    let _ = rpc.call("shutdown", json!({}));
    let _ = rpc.child.wait();
}

#[cfg(unix)]
#[test]
fn peer_cross_session_and_unauthorized_events_subscribe_are_refused() {
    use serde_json::json;
    use std::collections::BTreeMap;

    // 1. Authorized peer (`events.subscribe`) cannot subscribe to a switched-away or nonexistent session,
    //    and omitting `session_id` targets the currently open session rather than initialize's stale id.
    let (_home, mut rpc, s1_id, sock) = spawn_peer_rpc_fixture(&["one", "two"]);
    let (mut pr, mut pw) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut pr, &mut pw, 1, "initialize", json!({})).0.get("error").is_none());

    assert!(rpc.call("prompt", json!({ "text": "one", "wait": true })).get("error").is_none());
    let s2 = rpc.call("session.new", json!({}));
    let s2_id = s2["id"].as_str().unwrap().to_string();
    assert_ne!(s2_id, s1_id);

    let (cross_err, _) =
        peer_raw_call(&mut pr, &mut pw, 2, "events.subscribe", json!({ "session_id": s1_id, "last_seq": 0 }));
    assert_eq!(
        cross_err["error"]["data"]["code"], "unknown_session",
        "cross-session subscribe to closed s1 must be rejected: {cross_err}"
    );
    let (missing_err, _) =
        peer_raw_call(&mut pr, &mut pw, 3, "events.subscribe", json!({ "session_id": "nonexistent-session" }));
    assert_eq!(
        missing_err["error"]["data"]["code"], "unknown_session",
        "unknown session_id subscribe must be rejected: {missing_err}"
    );

    // Omitting `session_id` must target open `s2_id`, not stale `conn.session_id` (`s1_id`).
    let (omitted_ok, _) = peer_raw_call(&mut pr, &mut pw, 4, "events.subscribe", json!({}));
    assert!(omitted_ok.get("error").is_none(), "{omitted_ok}");
    assert!(rpc.call("prompt", json!({ "text": "two", "wait": true })).get("error").is_none());
    let t2 = read_raw_until_agent_end(&mut pr);
    assert!(t2.iter().all(|(_, v)| v["params"]["session_id"] == s2_id), "{t2:?}");
    let _ = rpc.call("shutdown", json!({}));
    let _ = rpc.child.wait();

    // 2. Peer with `allow = { "events" }` receives initial stream passively, while `events.subscribe` is denied.
    let (_home2, mut rpc2, _s2, sock2) = spawn_peer_rpc_fixture_with_allow(&["passive"], r#"{ "events" }"#);
    let (mut p2_r, mut p2_w) = wait_for_peer_raw(&sock2);
    assert!(peer_raw_call(&mut p2_r, &mut p2_w, 1, "initialize", json!({})).0.get("error").is_none());
    let (sub_denied, _) = peer_raw_call(&mut p2_r, &mut p2_w, 2, "events.subscribe", json!({}));
    assert!(sub_denied.get("error").is_some(), "allow = events must not grant events.subscribe: {sub_denied}");
    assert!(rpc2.call("prompt", json!({ "text": "passive", "wait": true })).get("error").is_none());
    let passive_ev = read_raw_until_agent_end(&mut p2_r);
    assert!(passive_ev.iter().any(|(_, v)| v["params"]["type"] == "agent/end"), "{passive_ev:?}");
    let _ = rpc2.call("shutdown", json!({}));
    let _ = rpc2.child.wait();

    // 3. Peer with no grants (`allow = {}`) cannot call `events.subscribe`.
    let (_home3, mut rpc3, _s3, sock3) = spawn_peer_rpc_fixture_with_allow(&[], r#"{}"#);
    let (mut p3_r, mut p3_w) = wait_for_peer_raw(&sock3);
    assert!(peer_raw_call(&mut p3_r, &mut p3_w, 1, "initialize", json!({})).0.get("error").is_none());
    let (denied3, _) = peer_raw_call(&mut p3_r, &mut p3_w, 2, "events.subscribe", json!({}));
    assert!(denied3.get("error").is_some(), "ungranted peer must be rejected: {denied3}");
    let _ = rpc3.call("shutdown", json!({}));
    let _ = rpc3.child.wait();

    // 4. First `filter_only` subscription on a connection without an existing cursor still updates
    //    `default_filter` for subsequent `session.new {}` switches (SF2).
    let home4 = tempfile::tempdir().unwrap();
    let script4 = home4.path().join("faux.json");
    std::fs::write(&script4, json!([{ "text": "after-filter" }]).to_string()).unwrap();
    let mut env4 = BTreeMap::new();
    env4.insert("MARE_HOME".into(), home4.path().display().to_string());
    env4.insert("MARE_FAUX_SCRIPT".into(), script4.display().to_string());
    let mut rpc4 = crate::common::rpc::RpcClient::spawn(&["--rpc", "--model", "faux/echo"], &env4, home4.path());
    let _ = rpc4.call("initialize", json!({}));
    let _ = rpc4.call("session.new", json!({ "subscribe": false }));
    let _ = rpc4.call("events.subscribe", json!({ "include": ["agent/end"] }));
    let s_next = rpc4.call("session.new", json!({}));
    let s_next_id = s_next["id"].as_str().unwrap().to_string();
    rpc4.events.clear();
    assert!(rpc4.call("prompt", json!({ "text": "after-filter", "wait": true })).get("error").is_none());
    while !rpc4.events.iter().any(|e| e["type"] == "agent/end") {
        let msg = rpc4.read();
        rpc4.dispatch(msg);
    }
    let next_types: Vec<&str> =
        rpc4.events.iter().filter(|e| e["session_id"] == s_next_id).filter_map(|e| e["type"].as_str()).collect();
    assert_eq!(next_types, vec!["agent/end"], "initial filter_only must update default_filter: {next_types:?}");
    let _ = rpc4.call("shutdown", json!({}));
    let _ = rpc4.child.wait();
}

#[cfg(unix)]
#[test]
fn rpc_narrow_include_then_widen_and_inflight_concurrent_replay() {
    use serde_json::json;
    use std::collections::BTreeMap;

    // 1. M2: `--rpc` starts with narrow `include = ["agent/*"]`, runs turn 1 emitting private
    //    `myplugin/progress` (with zero Lua listeners), then widens via `events.subscribe`.
    //    `taps_changed()` must keep `bus.quiet` dynamic so turn 2 delivers `myplugin/progress`.
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    let plugins = cfg.join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        cfg.join("init.lua"),
        r#"mare.setup { peer = { allow = { "events*", "events.subscribe", "prompt" } } }"#,
    )
    .unwrap();
    std::fs::write(
        plugins.join("progress-probe.lua"),
        r#"return {
            name = "progress-probe",
            inject = { "bus" },
            apply = function(ctx)
                local count = 0
                ctx:on("agent/start", function()
                    count = count + 1
                    ctx.bus:emit("myplugin/progress", { step = count })
                end)
            end,
        }"#,
    )
    .unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(
        &script,
        json!([
            { "text": "one" },
            { "text": "two" },
            { "tool_calls": [{ "name": "bash", "arguments": { "command": "touch should-not-run", "sandbox_permissions": "all", "justification": "test hold" } }] },
            { "text": "three" }
        ])
        .to_string(),
    )
    .unwrap();

    let mut env = BTreeMap::new();
    env.insert("MARE_HOME".into(), home.path().display().to_string());
    env.insert("MARE_FAUX_SCRIPT".into(), script.display().to_string());
    let mut rpc = crate::common::rpc::RpcClient::spawn(
        &["--rpc", "--peer", "--permission", "read-only", "--approval-policy", "ask", "--model", "faux/echo"],
        &env,
        home.path(),
    );
    let init = rpc.call("initialize", json!({ "capabilities": { "approvals": true } }));
    let s1_id = init["session_id"].as_str().unwrap().to_string();
    let sock = home.path().join("state/peers").join(format!("{}.sock", rpc.pid()));

    let (mut live_r, mut live_w) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut live_r, &mut live_w, 1, "initialize", json!({})).0.get("error").is_none());
    assert!(
        peer_raw_call(&mut live_r, &mut live_w, 2, "events.subscribe", json!({ "session_id": s1_id }))
            .0
            .get("error")
            .is_none()
    );

    let narrow = rpc.call("events.subscribe", json!({ "include": ["agent/*"] }));
    assert!(narrow.get("error").is_none(), "{narrow}");
    assert!(rpc.call("prompt", json!({ "text": "one", "wait": true })).get("error").is_none());
    while !rpc.events.iter().any(|e| e["type"] == "agent/end") {
        let msg = rpc.read();
        rpc.dispatch(msg);
    }
    assert!(
        !rpc.events.iter().any(|e| e["type"] == "myplugin/progress"),
        "narrow subscription must exclude myplugin/progress on turn 1"
    );

    // Widen filter via filter-only `events.subscribe`.
    rpc.events.clear();
    let widen = rpc.call("events.subscribe", json!({ "include": ["myplugin/progress", "agent/end"] }));
    assert!(widen.get("error").is_none(), "{widen}");
    assert!(rpc.call("prompt", json!({ "text": "two", "wait": true })).get("error").is_none());
    while !rpc.events.iter().any(|e| e["type"] == "agent/end") {
        let msg = rpc.read();
        rpc.dispatch(msg);
    }
    let widened_ev = rpc.events.iter().find(|e| e["type"] == "myplugin/progress").unwrap_or_else(|| {
        panic!(
            "M2 regression: widened subscription missed myplugin/progress due to stale bus.quiet cache: {:?}",
            rpc.events
        )
    });
    assert_eq!(widened_ev["data"]["step"], 2, "{widened_ev}");
    let epoch = widened_ev["session_epoch"].as_str().unwrap().to_string();

    // 2. Concurrent in-flight turn: pause mid-turn on `approval.request`, then subscribe a peer from
    //    `last_seq = 0`, verifying zero notifications precede the reply and seamless replay->live.
    rpc.events.clear();
    let prompt_req = rpc.request("prompt", json!({ "text": "hold", "wait": true }));
    let approval_req = loop {
        let msg = rpc.read();
        if msg.get("id").is_some() && msg["method"] == "approval.request" {
            break msg;
        }
        rpc.dispatch(msg);
    };
    let (mut pr, mut pw) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut pr, &mut pw, 1, "initialize", json!({})).0.get("error").is_none());
    let (sub_mid, pre_mid) = peer_raw_call(
        &mut pr,
        &mut pw,
        2,
        "events.subscribe",
        json!({ "session_id": s1_id, "session_epoch": epoch, "last_seq": 0 }),
    );
    assert!(pre_mid.is_empty(), "in-flight replay subscribe must not pre-deliver notifications: {pre_mid:?}");
    assert_eq!(sub_mid["result"]["mode"], "replay", "{sub_mid}");
    assert_eq!(sub_mid["result"]["seq"], 1, "{sub_mid}");

    // Read until peer receives the mid-turn `approval/requested` event, then release the approval.
    let mut mid_raw_all = Vec::new();
    loop {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut pr, &mut line).unwrap();
        let ev: serde_json::Value = serde_json::from_str(&line).unwrap();
        if ev["method"] != "event" {
            continue;
        }
        mid_raw_all.push(line);
        if ev["params"]["type"] == "approval/requested" {
            break;
        }
    }
    assert!(!mid_raw_all.is_empty());

    rpc.send(json!({
        "jsonrpc": "2.0",
        "id": approval_req["id"],
        "result": { "decision": "deny", "reason": "release hold" }
    }));
    loop {
        let msg = rpc.read();
        if msg.get("method").is_none() && msg["id"] == prompt_req {
            assert!(msg.get("error").is_none(), "{msg}");
            break;
        }
        rpc.dispatch(msg);
    }
    for (raw, _) in read_raw_until_agent_end(&mut pr) {
        mid_raw_all.push(raw);
    }
    // Live peer received turns 1, 2, and 3 (plus interleaved status/changed) up to turn 3's
    // `agent/end`; mid-turn replay->live peer must match byte-for-byte.
    let mut live_raw_all = Vec::new();
    let mut agent_ends = 0;
    while agent_ends < 3 {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut live_r, &mut line).unwrap();
        let ev: serde_json::Value = serde_json::from_str(&line).unwrap();
        if ev["method"] != "event" {
            continue;
        }
        if ev["params"]["type"] == "agent/end" {
            agent_ends += 1;
        }
        live_raw_all.push(line);
    }
    assert_eq!(mid_raw_all, live_raw_all, "mid-turn replay->live stream diverged from live peer");

    let _ = rpc.call("shutdown", json!({}));
    let _ = rpc.child.wait();
}

/// C3 acceptance (dsh `sdk-client.spec.ts:601`; Codex `thread_environments.rs:168`):
/// filtered `events.subscribe` replay skips excluded types without emitting spurious `lagged` /
/// `dropped` markers, keeps global `seq` numbers intact, and applies a subsequent filter-only
/// `events.subscribe` cleanly.
#[cfg(unix)]
#[test]
fn c3_filtered_replay_preserves_seq_gaps_without_spurious_loss_and_updates_filter() {
    use serde_json::json;
    use std::io::BufRead;

    let (_home, mut rpc, session_id, sock) = spawn_peer_rpc_fixture(&["one", "two", "three"]);
    let (mut live_r, mut live_w) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut live_r, &mut live_w, 1, "initialize", json!({})).0.get("error").is_none());
    assert!(
        peer_raw_call(&mut live_r, &mut live_w, 2, "events.subscribe", json!({ "session_id": session_id }))
            .0
            .get("error")
            .is_none()
    );

    // Turn 1: capture end seq + epoch cleanly while connected, then disconnect before turn 2.
    assert!(rpc.call("prompt", json!({ "text": "one", "wait": true })).get("error").is_none());
    let live_t1 = read_raw_until_agent_end(&mut live_r);
    let last_t1 = &live_t1.last().unwrap().1["params"];
    let epoch = last_t1["session_epoch"].as_str().unwrap().to_string();
    let seq_t1 = last_t1["seq"].as_u64().unwrap();

    // Turn 2 runs while second peer is offline; primary `live_r` captures all unfiltered events.
    assert!(rpc.call("prompt", json!({ "text": "two", "wait": true })).get("error").is_none());
    let live_t2 = read_raw_until_agent_end(&mut live_r);
    let expected_filtered: Vec<(String, u64)> = live_t2
        .iter()
        .filter(|(_, v)| matches!(v["params"]["type"].as_str(), Some("agent/start" | "agent/end")))
        .map(|(_, v)| (v["params"]["type"].as_str().unwrap().to_string(), v["params"]["seq"].as_u64().unwrap()))
        .collect();
    assert_eq!(expected_filtered.len(), 2);
    assert!(expected_filtered[1].1 > expected_filtered[0].1 + 1, "expected intermediate events between start and end");

    // Reconnect and replay Turn 2 with `include: ["agent/start", "agent/end"]`.
    let (mut p_r, mut p_w) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut p_r, &mut p_w, 1, "initialize", json!({})).0.get("error").is_none());
    let (sub_reply, pre) = peer_raw_call(
        &mut p_r,
        &mut p_w,
        2,
        "events.subscribe",
        json!({
            "session_id": session_id,
            "session_epoch": epoch,
            "last_seq": seq_t1,
            "include": ["agent/start", "agent/end"]
        }),
    );
    assert!(pre.is_empty(), "replay subscribe must not pre-deliver notifications: {pre:?}");
    assert_eq!(sub_reply["result"]["mode"], "replay", "{sub_reply}");
    assert_eq!(sub_reply["result"]["seq"].as_u64(), Some(seq_t1 + 1), "{sub_reply}");

    let mut replayed = Vec::new();
    loop {
        let mut line = String::new();
        assert!(p_r.read_line(&mut line).unwrap() > 0);
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        match v["method"].as_str() {
            Some("lagged" | "dropped") => panic!("filtered replay must not emit spurious loss markers: {v}"),
            Some("event") => {
                let ty = v["params"]["type"].as_str().unwrap().to_string();
                let seq = v["params"]["seq"].as_u64().unwrap();
                replayed.push((ty.clone(), seq));
                if ty == "agent/end" {
                    break;
                }
            }
            _ => {}
        }
    }
    assert_eq!(replayed, expected_filtered, "filtered replay must preserve exact seq gaps from live stream");

    // Narrow filter via filter-only `events.subscribe` and run Turn 3 -> only `agent/end` arrives.
    let (narrow_ok, _) = peer_raw_call(&mut p_r, &mut p_w, 3, "events.subscribe", json!({ "include": ["agent/end"] }));
    assert!(narrow_ok.get("error").is_none(), "{narrow_ok}");
    assert!(rpc.call("prompt", json!({ "text": "three", "wait": true })).get("error").is_none());
    let t3 = read_raw_until_agent_end(&mut p_r);
    let t3_types: Vec<&str> = t3.iter().map(|(_, v)| v["params"]["type"].as_str().unwrap()).collect();
    assert_eq!(t3_types, vec!["agent/end"], "narrowed live subscription must only deliver agent/end: {t3_types:?}");

    let _ = rpc.call("shutdown", json!({}));
    let _ = rpc.child.wait();
}

/// C3 acceptance (dsh `sdk-client.spec.ts:635,655`):
/// over real RPC/peer, overflowing the bounded 4096-entry log causes `events.subscribe` with an
/// evicted `last_seq` to fall back to `mode = "baseline"` + `lagged { from_seq, to_seq }`, and
/// emitting an oversized (> 1 MiB) event over RPC delivers `dropped { count: 1 }` without seq gap.
#[cfg(unix)]
#[test]
fn c3_rpc_evicted_last_seq_returns_baseline_with_lagged_and_oversized_emits_dropped() {
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::io::BufRead;

    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    let plugins = cfg.join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        cfg.join("init.lua"),
        r#"mare.setup { peer = { allow = { "events*", "events.subscribe", "prompt" } } }"#,
    )
    .unwrap();
    std::fs::write(
        plugins.join("c3-burst-probe.lua"),
        r#"return {
            name = "c3-burst-probe",
            inject = { "bus" },
            apply = function(ctx)
                ctx:on("agent/start", function(ev)
                    if ev and ev.text == "burst-evict" then
                        for i = 1, 4200 do
                            ctx.bus:emit("agent/notice", { level = "info", text = "n-" .. tostring(i) })
                        end
                    elseif ev and ev.text == "emit-oversized" then
                        ctx.bus:emit("agent/notice", { level = "info", text = "ok-before" })
                        ctx.bus:emit("agent/notice", { level = "info", text = string.rep("x", 1048576 + 100) })
                        ctx.bus:emit("agent/notice", { level = "info", text = "ok-after" })
                    end
                end)
            end,
        }"#,
    )
    .unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(
        &script,
        json!([
            { "text": "one" },
            { "text": "bursted" },
            { "text": "oversized-done" },
            { "text": "post-baseline" }
        ])
        .to_string(),
    )
    .unwrap();

    let mut env = BTreeMap::new();
    env.insert("MARE_HOME".into(), home.path().display().to_string());
    env.insert("MARE_FAUX_SCRIPT".into(), script.display().to_string());
    let mut rpc = crate::common::rpc::RpcClient::spawn(&["--rpc", "--peer", "--model", "faux/echo"], &env, home.path());
    let init = rpc.call("initialize", json!({}));
    let session_id = init["session_id"].as_str().unwrap().to_string();
    // Prevent the 4200-entry kernel burst from overflowing the primary RPC stdout queue (`OUT_QUEUE = 4096`).
    assert!(rpc.call("events.subscribe", json!({ "exclude": ["agent/notice"] })).get("error").is_none());
    let sock = home.path().join("state/peers").join(format!("{}.sock", rpc.pid()));

    // Peer 1 observes initial turn and records `seq_t1` + `epoch`, then disconnects.
    let (mut p1_r, mut p1_w) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut p1_r, &mut p1_w, 1, "initialize", json!({})).0.get("error").is_none());
    assert!(
        peer_raw_call(&mut p1_r, &mut p1_w, 2, "events.subscribe", json!({ "session_id": session_id }))
            .0
            .get("error")
            .is_none()
    );
    assert!(rpc.call("prompt", json!({ "text": "one", "wait": true })).get("error").is_none());
    let (epoch, seq_t1) = read_raw_until_idle(&mut p1_r);
    drop((p1_r, p1_w));

    // Exceed the 4096-entry EventLog cap so `seq_t1` is evicted.
    assert!(rpc.call("prompt", json!({ "text": "burst-evict", "wait": true })).get("error").is_none());

    // Reconnecting with the evicted `last_seq = seq_t1` must fall back to `mode = "baseline"` and emit `lagged`.
    let (mut p2_r, mut p2_w) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut p2_r, &mut p2_w, 1, "initialize", json!({})).0.get("error").is_none());
    let (sub_evicted, pre) = peer_raw_call(
        &mut p2_r,
        &mut p2_w,
        2,
        "events.subscribe",
        json!({ "session_id": session_id, "session_epoch": epoch, "last_seq": seq_t1 }),
    );
    assert!(pre.is_empty(), "baseline subscribe must not pre-deliver notifications: {pre:?}");
    assert_eq!(sub_evicted["result"]["mode"], "baseline", "{sub_evicted}");
    assert_eq!(sub_evicted["result"]["session_epoch"], epoch, "{sub_evicted}");

    let mut line = String::new();
    assert!(p2_r.read_line(&mut line).unwrap() > 0);
    let lagged: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(lagged["method"], "lagged", "expected lagged record after eviction: {lagged}");
    let from_seq = lagged["params"]["from_seq"].as_u64().unwrap();
    let to_seq = lagged["params"]["to_seq"].as_u64().unwrap();
    assert!(from_seq <= to_seq && from_seq >= 1, "invalid lagged seq range: {lagged}");

    // Oversized >1MiB event emits `dropped { count: 1 }` on live RPC peer stream with zero seq gap.
    assert!(rpc.call("prompt", json!({ "text": "emit-oversized", "wait": true })).get("error").is_none());
    let mut seq_before = None;
    let mut seq_after = None;
    let mut dropped_count = 0u64;
    loop {
        line.clear();
        assert!(p2_r.read_line(&mut line).unwrap() > 0);
        let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
        match msg["method"].as_str() {
            Some("dropped") => {
                dropped_count += msg["params"]["count"].as_u64().unwrap_or(0);
            }
            Some("event") => {
                if msg["params"]["type"] == "agent/notice" {
                    let txt = msg["params"]["data"]["text"].as_str().unwrap_or("");
                    let seq = msg["params"]["seq"].as_u64().unwrap();
                    if txt == "ok-before" {
                        seq_before = Some(seq);
                    } else if txt == "ok-after" {
                        seq_after = Some(seq);
                    }
                } else if msg["params"]["type"] == "agent/end" {
                    break;
                }
            }
            _ => {}
        }
    }
    assert_eq!(dropped_count, 1, "oversized (> 1 MiB) event must emit dropped count=1 over RPC");
    assert_eq!(
        seq_after,
        seq_before.map(|s| s + 1),
        "refused oversized event must not advance seq (before={seq_before:?}, after={seq_after:?})"
    );

    // Subsequent prompt keeps delivering cleanly after baseline+lagged+dropped.
    assert!(rpc.call("prompt", json!({ "text": "post-baseline", "wait": true })).get("error").is_none());
    let post = read_raw_until_agent_end(&mut p2_r);
    assert!(post.last().unwrap().1["params"]["seq"].as_u64().unwrap() > seq_after.unwrap());

    let _ = rpc.call("shutdown", json!({}));
    let _ = rpc.child.wait();
}

/// C3 acceptance (Codex `thread_name_persistence.rs:25`):
/// across process restart + `session.resume`, `session_epoch` rotates, `seq` restarts at `1`, and
/// calling `events.subscribe` with the previous process's `session_epoch` degrades to `mode = "baseline"` + `lagged`.
#[cfg(unix)]
#[test]
fn c3_session_epoch_resets_seq_on_process_restart_and_rejects_old_epoch_replay() {
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::io::BufRead;

    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("init.lua"),
        r#"mare.setup { peer = { allow = { "events*", "events.subscribe", "prompt" } } }"#,
    )
    .unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "proc1" }, { "text": "proc2" }]).to_string()).unwrap();

    let mut env = BTreeMap::new();
    env.insert("MARE_HOME".into(), home.path().display().to_string());
    env.insert("MARE_FAUX_SCRIPT".into(), script.display().to_string());

    // Process 1: run one turn in the initial persistent session, record (sid, epoch_1, tail_seq_1).
    let mut rpc1 = crate::common::rpc::RpcClient::spawn(&["--rpc", "--model", "faux/echo"], &env, home.path());
    let init1 = rpc1.call("initialize", json!({}));
    let sid = init1["session_id"].as_str().unwrap().to_string();
    rpc1.events.clear();
    assert!(rpc1.call("prompt", json!({ "text": "proc1", "wait": true })).get("error").is_none());
    while !rpc1.events.iter().any(|e| e["type"] == "agent/end") {
        let m = rpc1.read();
        rpc1.dispatch(m);
    }
    let epoch_1 = rpc1.events.last().unwrap()["session_epoch"].as_str().unwrap().to_string();
    let seq_1 = rpc1.events.last().unwrap()["seq"].as_u64().unwrap();
    assert!(seq_1 >= 2, "expected multiple events in process 1: {seq_1}");
    let _ = rpc1.call("shutdown", json!({}));
    let _ = rpc1.child.wait();

    // Process 2: resume the saved session from disk -> new `session_epoch`, `seq` restarts at 1.
    let mut rpc2 =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--peer", "--model", "faux/echo"], &env, home.path());
    let _ = rpc2.call("initialize", json!({}));
    let res = rpc2.call("session.resume", json!({ "session": sid }));
    assert_eq!(res["id"].as_str(), Some(sid.as_str()), "{res}");
    rpc2.events.clear();
    assert!(rpc2.call("prompt", json!({ "text": "proc2", "wait": true })).get("error").is_none());
    while !rpc2.events.iter().any(|e| e["type"] == "agent/end") {
        let m = rpc2.read();
        rpc2.dispatch(m);
    }
    let first_ev_2 = rpc2.events.first().unwrap().clone();
    let epoch_2 = first_ev_2["session_epoch"].as_str().unwrap().to_string();
    assert_ne!(epoch_2, epoch_1, "reopened session across restart must allocate a new session_epoch");
    assert_eq!(first_ev_2["seq"].as_u64(), Some(1), "new process epoch must restart seq at 1: {first_ev_2}");

    // Subscribe on peer with stale `epoch_1` and `last_seq = 1`: must degrade to `baseline` + `lagged`.
    let sock2 = home.path().join("state/peers").join(format!("{}.sock", rpc2.pid()));
    let (mut pr, mut pw) = wait_for_peer_raw(&sock2);
    assert!(peer_raw_call(&mut pr, &mut pw, 1, "initialize", json!({})).0.get("error").is_none());
    let (sub_stale, pre) = peer_raw_call(
        &mut pr,
        &mut pw,
        2,
        "events.subscribe",
        json!({ "session_id": sid, "session_epoch": epoch_1, "last_seq": 1 }),
    );
    assert!(pre.is_empty());
    assert_eq!(sub_stale["result"]["mode"], "baseline", "stale epoch from prior process must not replay: {sub_stale}");
    assert_eq!(sub_stale["result"]["session_epoch"], epoch_2, "{sub_stale}");

    let mut line = String::new();
    assert!(pr.read_line(&mut line).unwrap() > 0);
    let lagged: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(lagged["method"], "lagged", "expected lagged record on epoch mismatch: {lagged}");

    let _ = rpc2.call("shutdown", json!({}));
    let _ = rpc2.child.wait();
}

/// Real bug caught during C3 acceptance (`EventLogState` resets `epoch_counter = 1` on every process
/// start without a boot nonce): `initialize -> session.new` in process 1 produces `<sid>#3`, and
/// `initialize -> session.resume` in process 2 ALSO produces `<sid>#3`, causing silent epoch collision.
#[cfg(unix)]
#[ignore = "BUG(M4-2): EventLogState starts epoch_counter at 1 per process without a boot nonce, colliding at <sid>#3"]
#[test]
fn c3_cross_process_restart_equal_call_sequence_epoch_collision_bug() {
    use serde_json::json;
    use std::collections::BTreeMap;

    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "proc1" }, { "text": "proc2" }]).to_string()).unwrap();

    let mut env = BTreeMap::new();
    env.insert("MARE_HOME".into(), home.path().display().to_string());
    env.insert("MARE_FAUX_SCRIPT".into(), script.display().to_string());

    let mut rpc1 = crate::common::rpc::RpcClient::spawn(&["--rpc", "--model", "faux/echo"], &env, home.path());
    let _ = rpc1.call("initialize", json!({}));
    let s1 = rpc1.call("session.new", json!({}));
    let sid = s1["id"].as_str().unwrap().to_string();
    rpc1.events.clear();
    assert!(rpc1.call("prompt", json!({ "text": "proc1", "wait": true })).get("error").is_none());
    while !rpc1.events.iter().any(|e| e["type"] == "agent/end") {
        let m = rpc1.read();
        rpc1.dispatch(m);
    }
    let epoch_1 = rpc1.events.last().unwrap()["session_epoch"].as_str().unwrap().to_string();
    let _ = rpc1.call("shutdown", json!({}));
    let _ = rpc1.child.wait();

    let mut rpc2 = crate::common::rpc::RpcClient::spawn(&["--rpc", "--model", "faux/echo"], &env, home.path());
    let _ = rpc2.call("initialize", json!({}));
    let _ = rpc2.call("session.resume", json!({ "session": sid }));
    rpc2.events.clear();
    assert!(rpc2.call("prompt", json!({ "text": "proc2", "wait": true })).get("error").is_none());
    while !rpc2.events.iter().any(|e| e["type"] == "agent/end") {
        let m = rpc2.read();
        rpc2.dispatch(m);
    }
    let epoch_2 = rpc2.events.first().unwrap()["session_epoch"].as_str().unwrap().to_string();
    let _ = rpc2.call("shutdown", json!({}));
    let _ = rpc2.child.wait();

    assert_ne!(epoch_2, epoch_1, "different OS processes must not collide on session_epoch");
}

/// C3 acceptance (SPEC §5.8.3 part 7; dsh `sdk-client.spec.ts:699`, `run.spec.ts:141`):
/// deleted/cross-session `events.subscribe` rejects with `unknown_session`, external callers
/// have no `events.emit` RPC method, and caller-supplied envelope fields (`seq`, `session_epoch`)
/// never override host-assigned values.
#[cfg(unix)]
#[test]
fn c3_out_of_process_boundary_rejects_cross_session_and_forged_envelope_fields() {
    use serde_json::json;

    let (_home, mut rpc, s1_id, sock) = spawn_peer_rpc_fixture(&["one", "two", "three"]);
    let (mut pr, mut pw) = wait_for_peer_raw(&sock);
    assert!(peer_raw_call(&mut pr, &mut pw, 1, "initialize", json!({})).0.get("error").is_none());

    // Persist `s1_id` to disk before switching away and deleting it.
    assert!(rpc.call("prompt", json!({ "text": "one", "wait": true })).get("error").is_none());

    // Create & delete a second session, then verify subscribing to deleted/foreign session fails.
    let s2 = rpc.call("session.new", json!({}));
    let s2_id = s2["id"].as_str().unwrap().to_string();
    assert_ne!(s2_id, s1_id);
    let del = rpc.call("session.delete", json!({ "session": s1_id }));
    assert_eq!(del["deleted_id"].as_str(), Some(s1_id.as_str()), "{del}");

    let (del_err, _) =
        peer_raw_call(&mut pr, &mut pw, 2, "events.subscribe", json!({ "session_id": s1_id, "last_seq": 0 }));
    assert_eq!(del_err["error"]["data"]["code"], "unknown_session", "deleted session subscribe must fail: {del_err}");

    // Protocol exposes no `events.emit` method to external callers.
    let (emit_err, _) = peer_raw_call(&mut pr, &mut pw, 3, "events.emit", json!({ "type": "agent/end", "seq": 99999 }));
    assert_eq!(emit_err["error"]["code"], -32601, "external events.emit must not exist: {emit_err}");

    // Subscribe to active `s2_id` while passing forged envelope-like fields; host ignores them and assigns real seq=1..
    let (sub_ok, _) =
        peer_raw_call(&mut pr, &mut pw, 4, "events.subscribe", json!({ "session_id": s2_id, "seq": 99999 }));
    assert!(sub_ok.get("error").is_none(), "{sub_ok}");

    rpc.events.clear();
    assert!(rpc.call("prompt", json!({ "text": "two", "wait": true })).get("error").is_none());
    let peer_ev = read_raw_until_agent_end(&mut pr);
    assert!(peer_ev.iter().all(|(_, v)| v["params"]["session_id"] == s2_id));
    assert!(
        peer_ev.iter().all(|(_, v)| v["params"]["seq"].as_u64().unwrap() < 99999),
        "forged seq in subscribe params must never affect host seq assignment: {peer_ev:?}"
    );

    let _ = rpc.call("shutdown", json!({}));
    let _ = rpc.child.wait();
}
