use super::*;

/// Seed two sessions whose ids share the prefix `abcd` and a third, `Secret Gamma`, to archive.
fn seed_ambiguous_sessions(s: &Session) {
    let dir = s._home.path().join("state/sessions/seeded");
    std::fs::create_dir_all(&dir).unwrap();
    for (n, id, name) in [
        (1, "abcd1111-0000-0000-0000-000000000001", "Secret Alpha"),
        (2, "abcd2222-0000-0000-0000-000000000002", "Secret Beta"),
        (3, "efef3333-0000-0000-0000-000000000003", "Secret Gamma"),
    ] {
        std::fs::write(
            dir.join(format!("2026-01-0{n}T00-00-00_{n}.jsonl")),
            format!(
                "{}\n{}\n",
                json!({ "type": "session", "version": 2, "id": id, "cwd": "/tmp" }),
                json!({ "type": "name", "name": name }),
            ),
        )
        .unwrap();
    }
}

/// The whole error object a restricted caller received must not carry these.
const OTHER_SESSIONS: [&str; 6] = ["Secret Alpha", "Secret Beta", "abcd1111", "abcd2222", "efef3333", "2 sessions"];

fn assert_names_no_other_session(resp: &Value, ctx: &str) {
    let whole = resp["error"].to_string();
    for leak in OTHER_SESSIONS {
        assert!(!whole.contains(leak), "{ctx}: `{leak}` in {whole}");
    }
    // nothing beyond the code rides along, and the message carries no count or id digits (the
    // selectors these tests send contain none, so any digit came from other sessions)
    assert_eq!(resp["error"]["data"], json!({ "code": "invalid_arguments" }), "{ctx}: {whole}");
    let msg = resp["error"]["message"].as_str().unwrap_or_default();
    assert!(!msg.chars().any(|c| c.is_ascii_digit()), "{ctx}: a number in {msg}");
}

/// b13a / b16 SELECTOR-LEAK: a selector error from `session.resume` is an argument error for
/// everyone, but only a caller that may list sessions hears which sessions matched (ambiguous
/// prefix: titles and short ids; archived match: its short id). A peer granted only
/// `session.resume` learns nothing about other sessions — checked on the whole serialized error
/// object, not just its message.
/// Reference test: Kimi packages/acp-server/test/e2e-turn.test.ts:635 and :659 (the serialized
/// error carries no internal secret).
#[test]
fn session_resume_selector_errors_name_other_sessions_only_to_callers_who_may_list() {
    for (grant, may_list) in
        [(r#"allow = { "session.resume" }"#, false), (r#"allow = { "session.resume", "session.list" }"#, true)]
    {
        let mut s = session(json!([]), grant);
        seed_ambiguous_sessions(&s);
        let archived = s.primary.call_raw(
            "session.archive",
            json!({ "session_id": "efef3333-0000-0000-0000-000000000003" }),
            |_| json!(null),
        );
        assert!(archived.get("error").is_none(), "{archived}");
        let mut c = s.peer();

        let ambiguous = c.call_raw("session.resume", json!({ "session": "abcd" }), |_| json!(null));
        assert_eq!(ambiguous["error"]["data"]["code"], "invalid_arguments", "{ambiguous}");
        assert!(ambiguous["error"]["message"].as_str().unwrap().contains("give more of the id"), "{ambiguous}");
        let by_name = c.call_raw("session.resume", json!({ "session": "Secret Gamma" }), |_| json!(null));
        assert_eq!(by_name["error"]["data"]["code"], "invalid_arguments", "{by_name}");
        assert!(by_name["error"]["message"].as_str().unwrap().contains("archived"), "{by_name}");
        if may_list {
            let msg = ambiguous["error"]["message"].as_str().unwrap();
            for detail in ["Secret Alpha", "Secret Beta", "abcd1111", "abcd2222", "2 sessions"] {
                assert!(msg.contains(detail), "granted: `{detail}` missing from {ambiguous}");
            }
            assert!(by_name["error"]["message"].as_str().unwrap().contains("efef3333"), "{by_name}");
        } else {
            assert_names_no_other_session(&ambiguous, "ambiguous, resume-only grant");
            assert_names_no_other_session(&by_name, "archived, resume-only grant");
        }
        let none = c.call_raw("session.resume", json!({ "session": "zzzz-none" }), |_| json!(null));
        assert_eq!(none["error"]["data"]["code"], "invalid_arguments", "{none}");
        assert!(none["error"]["message"].as_str().unwrap().contains("zzzz-none"), "{none}");
        let empty = c.call_raw("session.resume", json!({ "session": "" }), |_| json!(null));
        assert_eq!(empty["error"]["data"]["code"], "invalid_arguments", "{empty}");
        s.shutdown();
    }
}

/// b16 SELECTOR-LEAK (should-fix): the grant is read at each call, so on one connection the
/// details follow `session.list` being revoked and granted again.
/// Reference test: dsh packages/api/gateway/tests/gateway-access.host.spec.ts:286 (one peer
/// before and after its access changes).
#[test]
fn selector_error_detail_follows_a_live_session_list_grant_on_the_same_connection() {
    let mut s = session(json!([]), r#"allow = { "session.resume", "session.list" }"#);
    seed_ambiguous_sessions(&s);
    let mut c = s.peer();
    // granted: every detail is there; revoked: none of them anywhere in the error object
    let ambiguous = |c: &mut Sock| {
        let r = c.call_raw("session.resume", json!({ "session": "abcd" }), |_| json!(null));
        assert_eq!(r["error"]["data"]["code"], "invalid_arguments", "{r}");
        r
    };
    let assert_detailed = |r: &Value, ctx: &str| {
        let whole = r["error"].to_string();
        for detail in ["Secret Alpha", "Secret Beta", "abcd1111", "abcd2222", "2 sessions"] {
            assert!(whole.contains(detail), "{ctx}: `{detail}` missing from {whole}");
        }
    };
    assert_detailed(&ambiguous(&mut c), "granted");
    let set = |s: &mut Session, allow: Value| {
        let r = s.primary.call_raw("options.set", json!({ "values": { "peer": { "allow": allow } } }), |_| json!(null));
        assert!(r.get("error").is_none(), "{r}");
    };
    set(&mut s, json!(["session.resume"]));
    assert_names_no_other_session(&ambiguous(&mut c), "revoked on the same connection");
    set(&mut s, json!(["session.resume", "session.list"]));
    assert_detailed(&ambiguous(&mut c), "granted again");
    s.shutdown();
}

/// b16 SELECTOR-LEAK: a failure that is not the caller's selector (here the session service's
/// listing throws, through a replacement service) stays a masked `internal` error even for a
/// caller who may list — nothing of the failure crosses the wire.
/// Reference test: Kimi packages/acp-server/test/e2e-turn.test.ts:659.
#[test]
fn session_resume_lookup_failure_is_masked_internal_for_peers() {
    let home_marker = tempfile::tempdir().unwrap();
    let marker = home_marker.path().join("fault-reached");
    // a replacement session service (same stub as the RPC selector tests) whose list() fails
    let plugin = format!(
        "local MARKER = {:?}\n{}",
        marker.to_string_lossy(),
        include_str!("../../fixtures/failing_session_list.lua")
    );
    let s = session_env(
        json!([]),
        r#"allow = { "session.resume", "session.list" }"#,
        false,
        &[],
        &[("session.lua", plugin.as_str())],
    );
    let mut c = s.peer();
    let r = c.call_raw("session.resume", json!({ "session": "abcd" }), |_| json!(null));
    assert!(marker.exists(), "the injected listing failure was never reached: {r}");
    assert_eq!(r["error"]["data"]["code"], "internal", "{r}");
    let whole = r["error"].to_string();
    assert!(!whole.contains("SECRET-MARKER") && !whole.contains("/secret/"), "{whole}");
}

/// b25 ADMIT #2: an inbound peer message whose delivery fails internally (here the receiving
/// session is poisoned with a reason carrying a secret marker and a path) tells the sender only
/// a fixed reason — for an ordinary delivery and for `queue_only`. The compaction-busy test above
/// keeps the positive case (a caller-actionable reason is passed on).
/// Reference test: Kimi packages/acp-server/test/e2e-turn.test.ts:659.
#[test]
fn inbound_message_internal_delivery_failure_reaches_the_sender_masked() {
    let poison = r#"
        return {
            name = "poison-on-ready-test",
            apply = function(ctx)
                ctx:on("app/ready", function()
                    mare.task.fail_session("SECRET-MARKER-9d2 journal broken at /secret/journal/path")
                end)
            end,
        }
    "#;
    let mut s = session_env(json!([]), "", true, &[], &[("poison_on_ready.lua", poison)]);
    let _wd = watchdog(s.child.id(), 45);
    let mut c = s.peer();
    for queue_only in [false, true] {
        let mut msg = message("trusted-admin");
        msg["queueOnly"] = json!(queue_only);
        let r = c.call_raw("peer.message", msg, |_| json!(null));
        assert_eq!(r["result"]["status"], "held", "{r}");
        let t0 = Instant::now();
        let ask = loop {
            assert!(t0.elapsed() < Duration::from_secs(30), "the receiving user was never asked");
            let m = s.primary.read();
            if m["method"] == "ui.select" {
                break m;
            }
        };
        s.primary.send(json!({ "jsonrpc": "2.0", "id": ask["id"], "result": { "index": 0 } }));
        let t0 = Instant::now();
        let status = loop {
            assert!(t0.elapsed() < Duration::from_secs(30), "sender got no status");
            let m = c.read();
            if m["method"] == "peer.message_status" {
                break m;
            }
        };
        assert_eq!(status["params"]["status"], "rejected", "queue_only={queue_only}: {status}");
        let whole = status["params"].to_string();
        assert!(
            !whole.contains("SECRET-MARKER") && !whole.contains("/secret/"),
            "queue_only={queue_only}: the internal failure crossed to the sender: {whole}"
        );
        assert_eq!(
            status["params"]["reason"], "internal error (details are in the log)",
            "queue_only={queue_only}: {status}"
        );
    }
    drop(c);
    s.shutdown();
}

#[test]
fn primary_and_readonly_peer_audits_never_expose_rewrite_only_execution_data() {
    let mut session = session_env_fixture(
        json!([
            {"tool_calls":[{"name":"audit_effect","arguments":{"visible":"public request"}}]},{"text":"done"}
        ]),
        "allow = { 'events.subscribe' }",
        false,
        &[],
        &[],
        true,
    );
    let _wd = watchdog(session.child.id(), 45);
    let mut peer = session.peer();
    peer.call_raw("events.subscribe",json!({"include":["tool/before","tool/approval","approval/requested","approval/resolved","item/started","item/completed"]}),|_|json!(null));
    let id = session.primary.request("prompt", json!({"text":"go","wait":true}));
    let mut primary_audit = false;
    loop {
        let line = session.primary.read();
        assert!(
            !line.to_string().contains(APPROVAL_PRIVACY_SECRET),
            "primary observer leaked execution-only data: {line}"
        );
        assert_ne!(line["method"], "stream.failed", "{line}");
        if line["method"] == "event" && line["params"]["type"] == "approval/resolved" {
            primary_audit = true;
            assert_eq!(line["params"]["data"]["result"]["call"].as_object().unwrap().len(), 2, "{line}");
        }
        if line["id"] == id && line.get("method").is_none() {
            assert!(line.get("error").is_none() && line.to_string().contains("observed"), "{line}");
            break;
        }
    }
    let mut peer_audit = false;
    let mut start = false;
    loop {
        let line = peer.read();
        assert!(!line.to_string().contains(APPROVAL_PRIVACY_SECRET), "readonly peer leaked execution-only data");
        assert_ne!(line["method"], "stream.failed", "{line}");
        if line["method"] == "event" {
            let event = &line["params"];
            if event["type"] == "approval/resolved" {
                peer_audit = true;
                assert_eq!(event["data"]["result"]["call"].as_object().unwrap().len(), 2);
            }
            if event["type"] == "item/started" && event["data"]["item"]["type"] == "tool_call" {
                start = true;
                assert_eq!(event["data"]["item"]["call"]["arguments"], json!({"visible":"public request"}));
            }
            if event["type"] == "item/completed" && event["data"]["item"]["type"] == "tool_call" {
                break;
            }
        }
    }
    assert!(primary_audit && peer_audit && start);
    assert!(session._home.path().join("work/private-audit-observed").exists());
    drop(peer);
    session.shutdown();
}

/// Sends `text` as an inbound peer message, confirms it on the primary's dialog and returns the
/// sender's `peer.message_status`.
fn deliver_confirmed(s: &mut Session, text: &str, queue_only: bool) -> Value {
    let mut c = s.peer();
    let r = c.call_raw(
        "peer.message",
        json!({ "from": { "name": "alice" }, "text": text, "queueOnly": queue_only }),
        |_| json!(null),
    );
    assert_eq!(r["result"]["status"], "held", "{r}");
    let t0 = Instant::now();
    let ask = loop {
        assert!(t0.elapsed() < Duration::from_secs(30), "the receiving user was never asked");
        let m = s.primary.read();
        if m["method"] == "ui.select" {
            break m;
        }
    };
    s.primary.send(json!({ "jsonrpc": "2.0", "id": ask["id"], "result": { "index": 0 } }));
    let t0 = Instant::now();
    loop {
        assert!(t0.elapsed() < Duration::from_secs(60), "sender got no status");
        let m = c.read();
        if m["method"] == "peer.message_status" {
            return m["params"].clone();
        }
    }
}

/// b44 A1-rebased #2: when the agent does not take an accepted message, the sender is told it
/// was rejected (with a reason), never "delivered".
#[test]
fn an_inbound_message_the_agent_refuses_is_not_reported_delivered() {
    let refuse = r#"return { name = "refuse-follow-up", inject = { "policy" }, apply = function(ctx)
        ctx.policy:voter("session/commit-ready", function() return { decision = "deny", reason = "refused by test" } end)
    end }"#;
    let mut s = session_env(json!([]), "", true, &[], &[("refuse-follow-up.lua", refuse)]);
    let _wd = watchdog(s.child.id(), 60);
    let status = deliver_confirmed(&mut s, "queue this", true);
    assert_eq!(status["status"], "rejected", "{status}");
    // the refusal's own text stays in the log: an internal delivery failure reaches the sender
    // masked (ADMIT b25 #2), so the reason is the fixed one
    assert_eq!(status["reason"], "internal error (details are in the log)", "{status}");
    s.shutdown();
}

#[test]
fn inbound_message_across_session_switch_is_discarded_and_not_delivered() {
    let mut s = session_ui(json!([{ "text": "ok" }, { "text": "ok" }]), "", true);
    let _wd = watchdog(s.child.id(), 45);
    let mut c = s.peer();
    for queue_only in [false, true] {
        let mut msg = message("trusted-admin");
        msg["queueOnly"] = json!(queue_only);
        let r = c.call_raw("peer.message", msg, |_| json!(null));
        assert_eq!(r["result"]["status"], "held", "queue_only={queue_only}: {r}");
        let t0 = Instant::now();
        let ask = loop {
            assert!(t0.elapsed() < Duration::from_secs(30), "the receiving user was never asked");
            let m = s.primary.read();
            if m["method"] == "ui.select" {
                break m;
            }
        };

        // Switch session while ui.select is pending; then approve the stale ui.select prompt.
        let switched = s.primary.call_raw("session.new", json!({}), |_| json!(null));
        assert!(switched.get("error").is_none(), "queue_only={queue_only}: session.new failed: {switched}");
        s.primary.send(json!({ "jsonrpc": "2.0", "id": ask["id"], "result": { "index": 0 } }));

        let t0 = Instant::now();
        let status = loop {
            assert!(t0.elapsed() < Duration::from_secs(30), "sender got no status");
            let m = c.read();
            if m["method"] == "peer.message_status" {
                break m;
            }
        };
        assert_eq!(
            status["params"]["status"], "rejected",
            "queue_only={queue_only}: stale inbound message approved after session switch must be rejected: {status}"
        );
        assert!(
            status["params"]["reason"].as_str().is_some_and(|r| !r.is_empty()),
            "queue_only={queue_only}: expected non-empty rejection reason on session switch: {status}"
        );

        let entries = s.primary.call_raw("session.entries", json!({}), |_| json!(null));
        let messages = entries["result"]["entries"]
            .as_array()
            .expect("session.entries array")
            .iter()
            .filter(|e| e["type"] == "message")
            .count();
        assert_eq!(
            messages, 0,
            "queue_only={queue_only}: discarded peer message must not be delivered to the new session: {entries}"
        );
    }
    s.shutdown();
}

#[cfg(unix)]
#[test]
fn events_list_peer_requires_grant_and_matches_primary() {
    let denied_session = session(json!([]), "");
    let _wd = watchdog(denied_session.child.id(), 45);
    let mut ungranted_peer = denied_session.peer();
    let denied = ungranted_peer.request("events.list", json!({}));
    let denied_msg = loop {
        let m = ungranted_peer.read();
        if m.get("id").and_then(Value::as_u64) == Some(denied) {
            break m;
        }
    };
    assert_eq!(denied_msg["error"]["code"], -32601, "{denied_msg}");
    drop(ungranted_peer);
    denied_session.shutdown();

    let mut allowed_session = session(json!([]), "allow = { 'events.list' }");
    let _wd2 = watchdog(allowed_session.child.id(), 45);
    let primary_list = allowed_session.primary.call_raw("events.list", json!({}), |_| json!(null));
    assert!(primary_list.get("error").is_none(), "{primary_list}");
    let mut peer = allowed_session.peer();
    let peer_list = peer.call_raw("events.list", json!({}), |_| json!(null));
    assert!(peer_list.get("error").is_none(), "{peer_list}");
    assert_eq!(peer_list["result"], primary_list["result"]);
    drop(peer);
    allowed_session.shutdown();
}
