//! `ctx.bus` (ck2-interface §14.12 ①): a native plugin's mare events go through the Rust entry —
//! the blocked-turn check, the event record and the taps (the RPC / headless streams, with
//! must_deliver backpressure) — and then the bus, legacy value-passing listeners included.

use crate::common::*;
use std::collections::BTreeMap;

fn write_plugin(home: &std::path::Path, name: &str, src: &str) {
    let dir = home.join("config/plugins");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{name}.lua")), src).unwrap();
}

/// A native plugin; the test calls `ctx.bus` through it (`mare._nat_bus(mode, ...)`).
const NATIVE: &str = r#"return { name = "nat", cordis = true, inject = { "bus" }, apply = function(ctx)
  mare._nat_bus = function(mode, ...) return ctx.bus[mode](ctx.bus, ...) end
  -- around form: passes its value on
  ctx:on("probe/wf", function(v, next) return next(v .. "N") end)
end }"#;

/// An old-style plugin: value passing (the legacy translation).
const LEGACY: &str = r#"return { name = "old", apply = function(ctx)
  ctx:on("probe/wf", function(v) return v .. "L" end)
end }"#;

/// A public event a native plugin emits through ctx.bus reaches an RPC client's event stream.
#[test]
fn a_native_bus_emit_of_a_public_event_reaches_the_rpc_client() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    write_plugin(
        &home,
        "nat",
        r#"return { name = "nat", cordis = true, inject = { "bus" }, apply = function(ctx)
  -- agent/start comes from the (legacy) agent through the bus to this native listener
  ctx:on("agent/start", function()
    ctx.bus:emit("agent/notice", { level = "info", text = "from the native bus" })
  end)
end }"#,
    );
    let env = BTreeMap::from([("MARE_HOME".to_string(), home.display().to_string())]);
    let mut c =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo", "--no-session"], &env, &work);
    c.call("initialize", serde_json::json!({}));
    c.call("prompt", serde_json::json!({ "text": "go", "wait": true }));
    let notice = loop {
        let e = c.wait_event("agent/notice");
        if e["data"]["text"] == "from the native bus" {
            break e;
        }
    };
    assert_eq!(notice["data"]["level"], "info", "{notice}");
    c.shutdown_and_wait();
}

/// A blocked turn refuses a frontend turn event emitted through ctx.bus (the Rust entry's check);
/// nothing starts.
#[tokio::test]
async fn a_native_bus_turn_event_is_refused_while_turns_are_blocked() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(env.home.path(), "nat", NATIVE);
        let h = mare_host::Host::new(env.host().user_plugins().no_session().faux(serde_json::json!([])).opts)
            .await
            .unwrap();
        expose(&h);
        exec(&h, "STARTED = false C:on('agent/start', function() STARTED = true end)").await;
        mare_shared::session_barrier::barrier(h.lua()).poison("the session is being replaced");
        let (ok, err, started): (bool, String, bool) = eval(
            &h,
            r#"local ok, err = pcall(mare._nat_bus, "emit_checked", "frontend/prompt", { text = "hi" })
               return ok, tostring(err), STARTED"#,
        )
        .await;
        assert!(!ok && err.contains("the session is being replaced"), "{err}");
        assert!(!started, "a turn started");
        h.shutdown().await;
    })
    .await
}

/// A must_deliver event emitted through ctx.bus waits for room in a full tap (the RPC/headless
/// stream's backpressure), and goes on once the tap drains.
#[tokio::test]
async fn a_native_bus_emit_of_a_must_deliver_event_waits_for_a_full_tap() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(env.home.path(), "nat", NATIVE);
        let h = mare_host::Host::new(env.host().user_plugins().no_session().opts).await.unwrap();
        expose(&h);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        h.kernel.add_tap(tx);
        // fill the tap
        h.kernel.emit_json("probe/filler", serde_json::json!({})).await;
        let lua = h.lua().clone();
        let emitted = tokio::task::spawn_local(async move {
            lua.load(r#"mare._nat_bus("emit", "session/probe-must-deliver", { n = 1 }) return true"#)
                .eval_async::<bool>()
                .await
                .unwrap()
        });
        // sleep-ok: negative window: a must_deliver emit is still pending after 200 ms while the full tap blocks
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!emitted.is_finished(), "a must_deliver emit did not wait for the full tap");
        let first = rx.recv().await.unwrap();
        assert_eq!(first.name, "probe/filler");
        assert!(emitted.await.unwrap());
        let second = rx.recv().await.unwrap();
        assert_eq!(second.name, "session/probe-must-deliver");
        h.shutdown().await;
    })
    .await
}

/// ctx.bus:waterfall over a legacy value-passing listener and a native around-form one: each step's
/// value goes on, in the bus's order (the old engine's semantics for the legacy one).
#[tokio::test]
async fn a_native_bus_waterfall_passes_values_through_legacy_and_native_listeners() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(env.home.path(), "nat", NATIVE);
        write_plugin(env.home.path(), "old", LEGACY);
        let h = mare_host::Host::new(env.host().user_plugins().no_session().opts).await.unwrap();
        expose(&h);
        let order = h.kernel.listener_owners("probe/wf");
        let expected: String = std::iter::once("s".to_string())
            .chain(order.iter().map(|o| if o == "old" { "L".into() } else { "N".into() }))
            .collect();
        assert_eq!(order.len(), 2, "{order:?}");
        let got: String = eval(&h, r#"return mare._nat_bus("waterfall", "probe/wf", "s")"#).await;
        assert_eq!(got, expected, "order {order:?}");
        let checked: String = eval(&h, r#"return mare._nat_bus("waterfall_checked", "probe/wf", "s")"#).await;
        assert_eq!(checked, expected);
        h.shutdown().await;
    })
    .await
}

/// B1: the listeners after a native one run in the emitter's context, not in the context the native
/// one registered in (X1). A native listener registered unrestricted and put first calls `next`
/// from a waterfall emitted inside a restricted tool context (a deny_read); the legacy listener
/// after it must still be denied — the RPC client's prepended tool/result hook and the spill
/// plugin after it.
#[tokio::test]
async fn the_listeners_after_a_native_ones_next_keep_the_emitters_restricted_context() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"
            ITEM = mare.spill.save("owner", "secret")
            C.cordis:on("probe/wf-x1", function(value, next) return next(value .. "N") end, { prepend = true })
            INNER = {}
            C:on("probe/wf-x1", function(value)
                INNER[#INNER + 1] = pcall(mare.spill.read, "owner", ITEM.handle)
                return value .. "L"
            end)
            local restricted = {sandbox={level="read-only",network=true,
                deny_read={mare.paths.state .. "/spill-results"}, accept_partial={"fs_deny_read"}}}
            assert(mare.exec.run(restricted, function()
                OUT = C.cordis.bus:waterfall("probe/wf-x1", "s")
                OUT_CHECKED = C.cordis.bus:waterfall_checked("probe/wf-x1", "s")
                return true
            end))
            "#,
        )
        .await;
        let owners = h.kernel.listener_owners("probe/wf-x1");
        let (out, checked, inner): (String, String, Vec<bool>) = eval(&h, "return OUT, OUT_CHECKED, INNER").await;
        h.shutdown().await;
        assert_eq!((out.as_str(), checked.as_str()), ("sNL", "sNL"), "the native one first: {owners:?}");
        // one read per entry, each in the emitter's restricted context
        assert_eq!(
            inner,
            [false, false],
            "the legacy listener's reads (waterfall, waterfall_checked) were allowed: {inner:?}"
        );
    })
    .await
}

/// An unchecked waterfall keeps going past a failing listener, with the value it was handed (the
/// old engine's waterfall); a checked one stops at it.
#[tokio::test]
async fn an_unchecked_waterfall_skips_a_failing_listener_and_keeps_the_value() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"
            C:on("probe/wf-fail", function(v) return v .. "a" end)
            C:on("probe/wf-fail", function() error("boom") end)
            C:on("probe/wf-fail", function(v) return v .. "c" end)
            C:on("probe/wf-false", function() return nil end)
            "#,
        )
        .await;
        let (out, checked, kept): (String, bool, bool) = eval(
            &h,
            r#"local bus = C.cordis.bus
            return bus:waterfall("probe/wf-fail", "s"),
              pcall(bus.waterfall_checked, bus, "probe/wf-fail", "s"),
              bus:waterfall("probe/wf-false", false) == false"#,
        )
        .await;
        h.shutdown().await;
        assert_eq!(out, "sac", "the rest of the chain's value");
        assert!(!checked, "a checked waterfall stops at the failing listener");
        assert!(kept, "nil keeps a false value");
    })
    .await
}
