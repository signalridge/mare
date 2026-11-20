use super::*;

/// rev-base p1 must-fix 2: a peer's `include` narrows its stream and never widens it. A peer
/// allowed `events.subscribe` that names a non-public event (`context/transform` carries the
/// whole history) receives only the public ones it named; `hooks.subscribe` refuses a
/// non-public event for a peer and accepts a public one.
#[test]
fn a_peer_include_or_hook_never_reaches_non_public_events() {
    let mut s = session(json!([{ "text": "primary done" }]), "allow = { 'events.subscribe', 'hooks.subscribe' }");
    let _wd = watchdog(s.child.id(), 45);
    let mut peer = s.peer_with(json!({ "callbacks": true }));
    let sub = peer.call_raw(
        "events.subscribe",
        json!({ "include": ["context/transform", "turn/started", "turn/completed"] }),
        |_| json!(null),
    );
    assert!(sub["error"].is_null(), "{sub}");
    let refused =
        peer.call_raw("hooks.subscribe", json!({ "event": "request/build", "callbacks": ["handle"] }), |_| json!(null));
    assert_eq!(err_code(&refused), -32602, "{refused}");
    let accepted =
        peer.call_raw("hooks.subscribe", json!({ "event": "status/changed", "callbacks": ["handle"] }), |_| {
            json!(null)
        });
    assert!(accepted["error"].is_null(), "{accepted}");

    let id = s.primary.request("prompt", json!({ "text": "go", "wait": true }));
    let mut seen = Vec::new();
    let mut hooked = 0;
    let mut barrier = None;
    loop {
        let m = peer.read();
        if m["method"] == "callback.call" {
            assert_eq!(m["params"]["arguments"]["mode"], "emit", "{m}");
            peer.send(json!({ "jsonrpc": "2.0", "id": m["id"], "result": null }));
            hooked += 1;
        } else if m["method"] == "event" {
            let kind = m["params"]["type"].as_str().unwrap().to_string();
            if kind == "turn/completed" && barrier.is_none() {
                // every reply waits for the events queued before it: nothing is still in flight
                barrier = Some(peer.request("status.get", json!({})));
            }
            seen.push(kind);
        } else if barrier.is_some() && m.get("id") == barrier.map(|b| json!(b)).as_ref() {
            break;
        }
        assert_ne!(m["method"], "stream.failed", "{m}");
    }
    let result = s.primary.wait_raw(id, |_| json!(null));
    assert_eq!(result["result"]["result"]["text"], "primary done", "{result}");
    assert!(seen.contains(&"turn/started".to_string()) && seen.contains(&"turn/completed".to_string()), "{seen:?}");
    assert!(!seen.iter().any(|k| k == "context/transform"), "a non-public event reached the peer: {seen:?}");
    assert!(hooked > 0, "the public hook was called");
    drop(peer);
    s.shutdown();
}

/// A service a peer may call that performs another operation for it, directly or from a task
/// branch it starts (`ctx:spawn`, a timer, `mare.task.select`).
const RELAY_PLUGIN: &str = r#"
return { name = "relay", inject = { "llm", "task" }, provide = { "relay" }, contracts = { relay = { methods = {
    run = { doc = "perform op for the caller, through via", expose = "both", access = "peer",
        params = { type = "object", properties = { op = { type = "string" }, via = { type = "string" },
            effort = { type = "string" } }, required = { "op", "via" }, additionalProperties = false },
        order = { "op", "via", "effort" }, result = { type = "object" } },
} } }, apply = function(ctx)
    local ops = {
        effort = function(effort) ctx.llm:set_effort(effort, { save = false }) end,
        model = function() ctx.llm:set_model("faux/echo2", { save = false }) end,
        logout = function() ctx.llm:logout("openai") end,
    }
    local function settle(start, f)
        local tx, rx = mare.task.channel()
        start(function() tx:send({ pcall(f) }) end)
        return rx:recv()
    end
    local via = {
        direct = function(f) return { pcall(f) } end,
        spawn = function(f) return settle(function(g) ctx.task:spawn(g) end, f) end,
        timer = function(f) return settle(function(g) ctx.task:after(1, g) end, f) end,
        select = function(f) local _, ok, err = mare.task.select(function() return pcall(f) end) return { ok, err } end,
    }
    local Relay = require("cordis").class("Relay", mare.Service)
    function Relay:constructor(c) Relay.super.constructor(self, c, "relay") end
    function Relay:run(op, how, effort)
        local r = via[how](function() return ops[op](effort) end)
        if not r[1] then error(r[2], 0) end
        return {}
    end
    ctx:plugin(Relay)
end }
"#;

/// rev-base p1 should-fix 3: authority follows a real peer through one relay service on every
/// task path. A granted `access = peer` operation succeeds and takes effect; an ungranted
/// `access = peer` operation and a granted-by-name `access = primary` one are refused, with no
/// effect, directly and through spawn, timer and select.
#[test]
fn a_peer_relay_keeps_its_authority_on_every_task_path() {
    let mut s = session_env(
        json!([]),
        r#"allow = { "relay.*", "llm.set_effort", "llm.logout" }"#,
        false,
        &[],
        &[("relay.lua", RELAY_PLUGIN)],
    );
    let _wd = watchdog(s.child.id(), 90);
    let p = &mut s.primary;
    let login =
        p.call_raw("llm.login", json!({ "provider": "openai", "method": "api_key", "key": "sk-relay" }), |_| {
            json!(null)
        });
    assert!(login["error"].is_null(), "{login}");
    // the stored credential itself, not `logged_in` (an inherited OPENAI_API_KEY would mask a removal)
    let home = s._home.path().to_owned();
    let stored = move || {
        fn find(dir: &std::path::Path) -> Option<String> {
            for e in std::fs::read_dir(dir).ok()?.flatten() {
                let p = e.path();
                if p.is_dir() {
                    if let Some(found) = find(&p) {
                        return Some(found);
                    }
                } else if p.file_name().is_some_and(|n| n == "auth.json") {
                    return std::fs::read_to_string(&p).ok();
                }
            }
            None
        }
        find(&home).is_some_and(|auth| auth.contains("sk-relay"))
    };
    assert!(stored(), "the login wrote no auth.json credential");
    let p = &mut s.primary;
    let sub = p.call_raw("events.subscribe", json!({ "include": ["model/changed"] }), |_| json!(null));
    assert!(sub["error"].is_null(), "{sub}");
    let mut peer = s.peer();
    for (i, how) in ["direct", "spawn", "timer", "select"].into_iter().enumerate() {
        let effort = ["low", "medium", "high", "low"][i];
        let ok = peer.call_raw("relay.run", json!({ "op": "effort", "via": how, "effort": effort }), |_| json!(null));
        assert_eq!(ok["result"], json!({}), "{how}: {ok}");
        for op in ["model", "logout"] {
            let denied = peer.call_raw("relay.run", json!({ "op": op, "via": how }), |_| json!(null));
            assert!(
                denied["error"].is_object() && denied["error"].to_string().contains("denied"),
                "{how}/{op} must be refused: {denied}"
            );
        }
        // read through a reply barrier (a reply waits for the events queued before it): the
        // granted effort took effect, the refused model switch never happened
        let id = s.primary.request("options.get", json!({ "keys": ["effort", "model"] }));
        let mut switches = Vec::new();
        let options = loop {
            let m = s.primary.read();
            if m["method"] == "event" {
                switches.push(m["params"].clone());
            } else if m["id"] == json!(id) {
                break m;
            }
        };
        assert!(switches.is_empty(), "{how}: a refused set_model switched the model: {switches:?}");
        assert_eq!(options["result"]["effort"], effort, "{how}: {options}");
        assert_eq!(options["result"]["model"], "faux/echo", "{how}: {options}");
        assert!(stored(), "{how}: a refused logout removed the stored credential");
    }
    drop(peer);
    s.shutdown();
}

/// API2b r1: what the session grants is checked again on every delivery. A peer registers a hook
/// on a public waterfall (`wfprobe/pass`, declared `mode = "waterfall", expose = "both"`); once the
/// owner withdraws `hooks.subscribe`, the still-registered hook receives nothing; granting again
/// restores it.
#[test]
fn a_withdrawn_grant_stops_an_already_registered_peer_hook() {
    let wf_plugin = r#"return {
    name = "wfprobe",
    inject = { "bus" },
    contracts = {
        wfprobe = {
            methods = {},
            events = {
                pass = {
                    doc = "public waterfall probe",
                    mode = "waterfall",
                    expose = "both",
                    delivery = "required",
                    ignorable = false,
                    data = { type = "object", additionalProperties = true },
                    result = { type = "object", additionalProperties = true },
                    example = {},
                },
            },
        },
    },
    apply = function(ctx)
        ctx:on("request/build", function(req, ev)
            ctx.bus:waterfall("wfprobe/pass", { ok = true })
            return ev.next(req)
        end)
    end,
}"#;
    let turns = json!([{ "text": "1" }, { "text": "2" }, { "text": "3" }]);
    let mut s = session_env(turns, r#"allow = { "hooks.subscribe" }"#, false, &[], &[("wfprobe.lua", wf_plugin)]);
    let _wd = watchdog(s.child.id(), 90);
    let mut peer = s.peer_with(json!({ "callbacks": true }));
    let sub =
        peer.call_raw("hooks.subscribe", json!({ "event": "wfprobe/pass", "callbacks": ["handle"] }), |_| json!(null));
    assert!(sub["error"].is_null(), "{sub}");
    // the peer answers every callback.call on its own thread and counts them
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = calls.clone();
    let answering = std::thread::spawn(move || {
        while let Some(m) = peer.read_optional().unwrap_or(None) {
            if m["method"] == "callback.call" {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                peer.send(json!({ "jsonrpc": "2.0", "id": m["id"], "result": { "next": true } }));
            }
        }
    });
    let turn = |s: &mut Session| {
        let before = calls.load(std::sync::atomic::Ordering::SeqCst);
        let r = s.primary.call_raw("prompt", json!({ "text": "go", "wait": true }), |_| json!(null));
        assert!(r["error"].is_null() && r["result"]["result"]["error"].is_null(), "{r}");
        calls.load(std::sync::atomic::Ordering::SeqCst) - before
    };
    let set = |s: &mut Session, values: Value| {
        let r = s.primary.call_raw("options.set", json!({ "values": values }), |_| json!(null));
        assert!(r["error"].is_null(), "{r}");
    };
    assert!(turn(&mut s) > 0, "the granted hook is called");
    set(&mut s, json!({ "peer": { "allow": [] } }));
    assert_eq!(turn(&mut s), 0, "a hook after hooks.subscribe was withdrawn");
    set(&mut s, json!({ "peer": { "allow": ["hooks.subscribe"] } }));
    assert!(turn(&mut s) > 0, "granted again");
    s.shutdown();
    answering.join().unwrap();
}

/// CK-2 audit B4 #3: a peer granted `hooks.subscribe` registers a remote voter on a public policy
/// decision point (`gate/check`, declared `mode = "policy", expose = "both"`). The rpc layer
/// registers it under its own identity (the peer's grant is checked by the protocol, not by the
/// policy contract), the peer is asked on the model's tool call, and once the owner withdraws the
/// grant it is asked no more.
#[test]
fn a_granted_peer_registers_a_remote_voter_and_a_withdrawn_grant_stops_it() {
    let gate_plugin = r#"return {
    name = "gate",
    inject = { "policy" },
    contracts = {
        gate = {
            methods = {},
            events = {
                check = {
                    doc = "public policy check",
                    mode = "policy",
                    expose = "both",
                    delivery = "required",
                    ignorable = false,
                    data = { type = "object", properties = { tool = { type = "string" } } },
                    example = { tool = "read" },
                },
            },
        },
    },
    apply = function(ctx)
        ctx.policy:voter("tool/before", function(call)
            return ctx.policy:decide("gate/check", { { tool = call.name } })
        end)
    end,
}"#;
    let call = json!({ "tool_calls": [{ "name": "read", "arguments": { "path": "a.txt" } }] });
    let turns = json!([call, { "text": "1" }, call, { "text": "2" }]);
    let mut s = session_env(turns, r#"allow = { "hooks.subscribe" }"#, false, &[], &[("gate.lua", gate_plugin)]);
    let _wd = watchdog(s.child.id(), 90);
    let mut peer = s.peer_with(json!({ "callbacks": true }));
    let sub =
        peer.call_raw("hooks.subscribe", json!({ "event": "gate/check", "callbacks": ["handle"] }), |_| json!(null));
    assert!(sub["error"].is_null(), "a granted peer's voter on a public point: {sub}");
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = asked.clone();
    let answering = std::thread::spawn(move || {
        while let Some(m) = peer.read_optional().unwrap_or(None) {
            if m["method"] == "callback.call" && m["params"]["arguments"]["event"] == "gate/check" {
                assert_eq!(m["params"]["arguments"]["mode"], "policy", "{m}");
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                peer.send(json!({ "jsonrpc": "2.0", "id": m["id"], "result": { "value": { "decision": "allow" } } }));
            }
        }
    });
    let turn = |s: &mut Session| {
        let before = asked.load(std::sync::atomic::Ordering::SeqCst);
        let r = s.primary.call_raw("prompt", json!({ "text": "go", "wait": true }), |_| json!(null));
        assert!(r["error"].is_null() && r["result"]["result"]["error"].is_null(), "{r}");
        asked.load(std::sync::atomic::Ordering::SeqCst) - before
    };
    assert_eq!(turn(&mut s), 1, "the peer's voter is asked on the tool call");
    let r = s.primary.call_raw("options.set", json!({ "values": { "peer": { "allow": [] } } }), |_| json!(null));
    assert!(r["error"].is_null(), "{r}");
    assert_eq!(turn(&mut s), 0, "a voter whose hooks.subscribe was withdrawn is not asked");
    s.shutdown();
    answering.join().unwrap();
}

/// The same per-delivery check for a peer's notification (a protocol emit): a registered
/// `status/changed` hook is told while hooks.subscribe is granted, and nothing once the owner
/// withdraws it.
#[test]
fn a_withdrawn_grant_stops_an_already_registered_peer_notification() {
    let turns = json!([{ "text": "1" }, { "text": "2" }]);
    let mut s = session(turns, r#"allow = { "hooks.subscribe" }"#);
    let _wd = watchdog(s.child.id(), 90);
    let mut peer = s.peer_with(json!({ "callbacks": true }));
    let sub = peer
        .call_raw("hooks.subscribe", json!({ "event": "status/changed", "callbacks": ["handle"] }), |_| json!(null));
    assert!(sub["error"].is_null(), "{sub}");
    let notified_until_barrier = |peer: &mut Sock| {
        let barrier = json!(peer.request("status.get", json!({})));
        let mut n = 0;
        loop {
            let m = peer.read();
            if m["method"] == "callback.call" {
                peer.send(json!({ "jsonrpc": "2.0", "id": m["id"], "result": null }));
                n += 1;
            } else if m.get("id") == Some(&barrier) {
                return n;
            }
        }
    };
    let turn = |s: &mut Session, peer: &mut Sock| {
        let r = s.primary.call_raw("prompt", json!({ "text": "go", "wait": true }), |_| json!(null));
        assert!(r["error"].is_null() && r["result"]["result"]["error"].is_null(), "{r}");
        notified_until_barrier(peer)
    };
    assert!(turn(&mut s, &mut peer) > 0, "the granted notification is sent");
    // what the first turn still had in flight is read before the grant changes
    let _ = notified_until_barrier(&mut peer);
    let r = s.primary.call_raw("options.set", json!({ "values": { "peer": { "allow": [] } } }), |_| json!(null));
    assert!(r["error"].is_null(), "{r}");
    // every notification from the withdrawal on: up to the barrier after the next turn
    assert_eq!(turn(&mut s, &mut peer), 0, "a notification after hooks.subscribe was withdrawn");
    s.shutdown();
    // and none later, up to the connection's end: only Ok(0) is the end; a read or parse error fails
    let mut late = 0;
    while let Some(m) = peer.read_optional().expect("reading the peer connection") {
        if m["method"] == "callback.call" {
            late += 1;
        }
    }
    assert_eq!(late, 0, "a notification after hooks.subscribe was withdrawn, before the session ended");
}

/// The former local channel's events never leave the process (ck2-interface §14.12 ②, headless
/// PROCESS_ONLY), whatever the owner's `public_events` says: with `pipeline/*` and `provider/*`
/// configured public, a plugin's pipeline/approval-decided (a full in-process value) and
/// provider/request (a secret) reach neither the primary's RPC event stream nor a peer's, and a
/// remote hook on them is refused for both; a public marker emitted after them arrives.
#[test]
fn process_only_events_never_reach_rpc_streams_or_remote_hooks() {
    let leaker = r#"return { name = "leaker", inject = { "bus" }, apply = function(ctx)
  ctx:on("turn/started", function()
    pcall(ctx.bus.emit, ctx.bus, "pipeline/approval-decided", { secret = "synthetic-secret-1" })
    pcall(ctx.bus.emit, ctx.bus, "provider/request", { headers = { authorization = "synthetic-secret-2" } })
    ctx.bus:emit("notice", { level = "info", text = "after the process-only events" })
  end)
end }"#;
    let mut s = session_env(
        json!([{ "text": "done" }]),
        r#"allow = { "events.subscribe", "hooks.subscribe" }"#,
        false,
        &[],
        &[("leaker.lua", leaker)],
    );
    let _wd = watchdog(s.child.id(), 60);
    let mut peer = s.peer_with(json!({ "callbacks": true }));
    let sub = peer.call_raw(
        "events.subscribe",
        json!({ "include": ["pipeline/approval-decided", "provider/request", "notice"] }),
        |_| json!(null),
    );
    assert!(sub["error"].is_null(), "{sub}");
    for event in ["pipeline/approval-decided", "provider/request"] {
        let hooks = json!({ "event": event, "callbacks": ["handle"] });
        let r = s.primary.call_raw("hooks.subscribe", hooks.clone(), |_| json!(null));
        assert_eq!(err_code(&r), -32602, "primary {event}: {r}");
        let r = peer.call_raw("hooks.subscribe", hooks, |_| json!(null));
        assert_eq!(err_code(&r), -32602, "peer {event}: {r}");
    }
    let id = s.primary.request("prompt", json!({ "text": "go", "wait": true }));
    let mut primary_frames = Vec::new();
    loop {
        let m = s.primary.read();
        if m.get("id") == Some(&json!(id)) {
            break;
        }
        primary_frames.push(m);
    }
    let mut peer_frames = Vec::new();
    loop {
        let m = peer.read();
        let marker = m["params"]["type"] == "notice" && m["params"]["data"]["text"] == "after the process-only events";
        peer_frames.push(m);
        if marker {
            break;
        }
    }
    for (who, frames) in [("primary", &primary_frames), ("peer", &peer_frames)] {
        let text = serde_json::to_string(frames).unwrap();
        assert!(!text.contains("synthetic-secret"), "{who} got a process-only value: {text}");
        assert!(!text.contains("pipeline/") && !text.contains("provider/request"), "{who}: {text}");
    }
    assert!(
        serde_json::to_string(&primary_frames).unwrap().contains("after the process-only events"),
        "the public marker reached the primary"
    );
    s.shutdown();
}
