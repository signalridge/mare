use super::{kernel, src};

#[tokio::test]
async fn a_full_event_tap_drops_and_coalesces_ui_events_but_blocks_for_must_deliver_ones() {
    tokio::task::LocalSet::new().run_until(tap_inner()).await
}

async fn tap_inner() {
    let k = kernel();
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    k.add_tap(tx);
    for _ in 0..5 {
        k.emit("status/changed", mlua::MultiValue::new()).await;
    }
    let names = |rx: &mut tokio::sync::mpsc::Receiver<mare_kernel::TapEvent>| {
        let mut v = vec![];
        while let Ok(ev) = rx.try_recv() {
            v.push((ev.name, ev.payload));
        }
        v
    };
    assert_eq!(names(&mut rx).len(), 2, "the channel is bounded: the rest were dropped");
    k.emit("status/changed", mlua::MultiValue::new()).await;
    let got = names(&mut rx);
    assert_eq!(got[0].0, "kernel/tap-dropped");
    assert_eq!(got[0].1["count"], 3, "the drops are reported as one event");
    assert_eq!(got[1].0, "status/changed");
    // full again: a must-deliver event waits for room instead of being dropped
    k.emit("status/changed", mlua::MultiValue::new()).await;
    k.emit("status/changed", mlua::MultiValue::new()).await;
    let k2 = k.clone();
    let done = tokio::task::spawn_local(async move { k2.emit("agent/turn-end", mlua::MultiValue::new()).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!done.is_finished(), "the producer waits while the tap is full");
    rx.recv().await.unwrap();
    done.await.unwrap();
    let rest: Vec<String> = names(&mut rx).into_iter().map(|(n, _)| n).collect();
    assert_eq!(rest, ["status/changed", "agent/turn-end"]);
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
                ctx:on_local("provider/request", function(w) w.rewritten = true; return w end)
                ctx:on_local("provider/transport", function() return "handled" end)
                ctx:on_local("provider/event", function() mare._provider_event = true end)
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
            let rewritten = k.waterfall_local("provider/request", wire.clone(), mlua::MultiValue::new()).await;
            assert!(rewritten.as_table().unwrap().get::<bool>("rewritten").unwrap());
            let result = k.bail_local("provider/transport", mlua::MultiValue::from_vec(vec![wire.clone()])).await;
            assert_eq!(result.as_string().unwrap().to_str().unwrap(), "handled");
            k.emit_local("provider/event", mlua::MultiValue::from_vec(vec![wire])).await;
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
async fn reliable_tap_failure_is_independent_and_never_silent() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let (slow_tx, mut slow_rx) = tokio::sync::mpsc::channel(1);
            let (fast_tx, mut fast_rx) = tokio::sync::mpsc::channel(8);
            let wants = std::sync::Arc::new(|_: &str| Some(true));
            let mut slow_failure = k.add_reliable_tap(slow_tx, 1024, 512, wants.clone());
            let fast_failure = k.add_reliable_tap(fast_tx, 1024, 512, wants);
            k.emit_json("agent/message", serde_json::json!({"n": 1})).await;
            k.emit_json("agent/message", serde_json::json!({"n": 2})).await;
            slow_failure.changed().await.unwrap();
            assert!(slow_failure.borrow().is_some());
            assert!(fast_failure.borrow().is_none());
            assert_eq!(slow_rx.recv().await.unwrap().event.payload["n"], 1);
            assert!(slow_rx.recv().await.is_none());
            assert_eq!(fast_rx.recv().await.unwrap().event.payload["n"], 1);
            assert_eq!(fast_rx.recv().await.unwrap().event.payload["n"], 2);
            k.emit_local(
                "provider/request",
                mlua::MultiValue::from_vec(vec![
                    mare_shared::lua::json_to_lua(k.lua(), &serde_json::json!({"secret": "x"})).unwrap(),
                ]),
            )
            .await;
            assert!(fast_rx.try_recv().is_err());
        })
        .await;
}

#[tokio::test]
async fn reliable_tap_rejects_oversized_items_and_releases_budget() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let mut failure = k.add_reliable_tap(tx, 128, 64, std::sync::Arc::new(|_| Some(true)));
            k.emit_json("x", serde_json::json!("123456789")).await;
            let held = rx.recv().await.unwrap();
            k.emit_json("x", serde_json::json!("123456789")).await;
            drop(held);
            drop(rx.recv().await.unwrap());
            assert!(failure.borrow().is_none());
            k.emit_json("x", serde_json::json!("a".repeat(80))).await;
            failure.changed().await.unwrap();
            assert!(failure.borrow().as_deref().unwrap().contains("budget"));
            assert!(rx.recv().await.is_none());
        })
        .await;
}

#[tokio::test]
async fn reliable_tap_conversion_failure_ends_only_that_subscription() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let (tx, mut rx) = tokio::sync::mpsc::channel(2);
            let mut failure =
                k.add_reliable_tap(tx, 128, 128, std::sync::Arc::new(|e| (e == "selected").then_some(true)));
            let function = k.lua().create_function(|_, ()| Ok(())).unwrap();
            k.emit("selected", mlua::MultiValue::from_vec(vec![mlua::Value::Function(function)])).await;
            tokio::time::timeout(std::time::Duration::from_secs(1), failure.changed()).await.unwrap().unwrap();
            assert!(failure.borrow().as_deref().unwrap().contains("conversion"));
            assert!(rx.recv().await.is_none());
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
async fn headless_tap_waits_for_required_events_and_orders_lagged_markers() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            let _tap = k.add_headless_tap(
                tx,
                std::sync::Arc::new(|name| {
                    Some(mare_kernel::HeadlessSelection { selected: true, required: name == "required" })
                }),
            );
            k.emit_json("best-effort", serde_json::json!({"n": 1})).await;
            k.emit_json("best-effort", serde_json::json!({"n": 2})).await;

            let k2 = k.clone();
            let mut required = tokio::task::spawn_local(async move {
                k2.emit_json("required", serde_json::json!({"n": 3})).await;
            });
            assert!(tokio::time::timeout(std::time::Duration::from_millis(10), &mut required).await.is_err());

            let first = rx.recv().await.unwrap();
            let mare_kernel::HeadlessRecord::Event(first) = first.record else { panic!("expected event") };
            assert_eq!(first.payload["n"], 1);
            let marker = rx.recv().await.unwrap();
            assert!(marker.selected);
            let mare_kernel::HeadlessRecord::Lagged { skipped } = marker.record else { panic!("expected lagged") };
            assert_eq!(skipped, 1);
            let last = rx.recv().await.unwrap();
            let mare_kernel::HeadlessRecord::Event(last) = last.record else { panic!("expected required event") };
            assert_eq!(last.name, "required");
            assert_eq!(last.payload["n"], 3);
            required.await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn headless_tap_flushes_trailing_lagged_and_accepts_large_required_records() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = kernel();
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            let tap = k.add_headless_tap(
                tx,
                std::sync::Arc::new(|name| {
                    Some(mare_kernel::HeadlessSelection { selected: true, required: name == "required" })
                }),
            );
            k.emit_json("best-effort", serde_json::json!({"n": 1})).await;
            k.emit_json("best-effort", serde_json::json!({"n": 2})).await;
            let first = rx.recv().await.unwrap();
            assert!(matches!(first.record, mare_kernel::HeadlessRecord::Event(_)));
            tap.flush_lagged().await.unwrap();
            let marker = rx.recv().await.unwrap();
            let mare_kernel::HeadlessRecord::Lagged { skipped } = marker.record else { panic!("expected lagged") };
            assert_eq!(skipped, 1);

            let large = "x".repeat(64 * 1024 * 1024 + 1);
            k.emit_json("required", serde_json::json!({"text": large})).await;
            let event = rx.recv().await.unwrap();
            let mare_kernel::HeadlessRecord::Event(event) = event.record else { panic!("expected event") };
            assert_eq!(event.payload["text"].as_str().unwrap().len(), 64 * 1024 * 1024 + 1);
        })
        .await;
}
