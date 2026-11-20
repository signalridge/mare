//! Pre-admission RPC prompt race tests (using `Host` + `serve` over duplex with an `agent.prompt`
//! gate instead of `frontend/prompt`).

use std::sync::atomic::{AtomicUsize, Ordering};

use super::tests::{HOST_LOCK, rpc_read, rpc_send};
use super::*;

type Reader = BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>;
type Writer = tokio::io::WriteHalf<tokio::io::DuplexStream>;

struct RaceRig {
    host: Arc<Host>,
    server: tokio::task::JoinHandle<()>,
    cr: Reader,
    cw: Writer,
    _dir: tempfile::TempDir,
}

async fn start_race_rig(script: J, nth_gate: usize) -> (RaceRig, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(mare_host::HostOptions {
        cwd: dir.path().to_owned(),
        mode: mare_plugin::Mode::Print,
        config: json!({
            "model": "faux/echo",
            "plugins": {
                "permissions": { "enabled": false },
                "provider-faux": { "script_json": script.to_string() },
            },
        }),
        load_init: false,
        project_trusted: false,
        args: json!({}),
        no_user_plugins: true,
    })
    .await
    .unwrap();

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    {
        let agent_tbl = host.service_table("agent").unwrap();
        let orig: mlua::Function = agent_tbl.get("prompt").unwrap();
        let seen = Arc::new(AtomicUsize::new(0));
        let entered_c = entered.clone();
        let release_c = release.clone();
        let wrapped = host
            .lua()
            .create_async_function(move |_, args: mlua::MultiValue| {
                let orig = orig.clone();
                let seen = seen.clone();
                let entered = entered_c.clone();
                let release = release_c.clone();
                async move {
                    if seen.fetch_add(1, Ordering::SeqCst) + 1 == nth_gate {
                        entered.notify_one();
                        release.notified().await;
                    }
                    orig.call_async::<mlua::MultiValue>(args).await
                }
            })
            .unwrap();
        agent_tbl.set("prompt", wrapped).unwrap();
    }

    let (client, server) = tokio::io::duplex(1 << 20);
    let (sr, sw) = tokio::io::split(server);
    let server = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
    let (cr, cw) = tokio::io::split(client);
    let rig = RaceRig { host, server, cr: BufReader::new(cr), cw, _dir: dir };
    (rig, entered, release)
}

async fn finish_rig(rig: RaceRig) {
    rig.server.abort();
    let _ = rig.server.await;
    rig.host.shutdown().await;
}

#[derive(Default)]
struct Events {
    starts: usize,
    ends: usize,
    streams: usize,
    types: Vec<String>,
}

impl Events {
    fn note(&mut self, m: &J) {
        if m.get("method").and_then(J::as_str) == Some("event") {
            let kind = m["params"]["type"].as_str().unwrap_or("?").to_string();
            match kind.as_str() {
                "turn/started" | "agent/start" => self.starts += 1,
                "turn/completed" | "agent/end" => self.ends += 1,
                "item/delta" | "agent/stream" => self.streams += 1,
                _ => {}
            }
            self.types.push(kind);
        }
    }

    async fn wait_reply(&mut self, cr: &mut Reader, id: &str) -> J {
        loop {
            let mut line = String::new();
            let n = tokio::time::timeout(Duration::from_secs(5), cr.read_line(&mut line))
                .await
                .unwrap_or_else(|e| panic!("timeout waiting for `{id}`: {e}"))
                .unwrap();
            assert!(n > 0, "EOF waiting for `{id}`, events={:?}", self.types);
            let m: J = serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad json for `{id}` ({line:?}): {e}"));
            assert_ne!(
                m.get("method").and_then(J::as_str),
                Some("stream.failed"),
                "stream.failed waiting for `{id}` (events={:?}): {m}",
                self.types
            );
            if m.get("method").is_none() && m["id"] == id {
                return m;
            }
            self.note(&m);
        }
    }
}

async fn call_req(cr: &mut Reader, cw: &mut Writer, seen: &mut Events, id: &str, method: &str, params: J) -> J {
    rpc_send(cw, json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).await;
    seen.wait_reply(cr, id).await
}

#[tokio::test]
async fn rpc_prompt_is_refused_when_the_session_changes_before_admission() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _guard = HOST_LOCK.lock().await;
            let (mut rig, entered, release) =
                start_race_rig(json!([{ "text": "ran once" }, { "text": "ran twice" }]), 1).await;
            let mut seen = Events::default();
            let init = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "init", "initialize", json!({})).await;
            assert!(init["error"].is_null(), "{init}");
            call_req(
                &mut rig.cr,
                &mut rig.cw,
                &mut seen,
                "sub",
                "events.subscribe",
                json!({ "include": ["turn/started", "turn/completed"] }),
            )
            .await;
            let old = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "snew1", "session.create", json!({})).await;
            let old_id = old["result"]["session_id"].as_str().expect("session.create returns session_id").to_string();

            let params = json!({ "text": "run me", "wait": false, "requestId": "req-session-moved" });
            rpc_send(&mut rig.cw, json!({"jsonrpc":"2.0","id":"req-a","method":"prompt","params":params})).await;
            entered.notified().await;

            let new = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "snew2", "session.create", json!({})).await;
            assert_ne!(new["result"]["session_id"].as_str(), Some(old_id.as_str()), "{new}");
            release.notify_one();

            let resp_a = seen.wait_reply(&mut rig.cr, "req-a").await;
            let msg = resp_a["error"]["message"].as_str().unwrap_or_default();
            assert!(msg.contains("session changed"), "A must be refused: {resp_a}");
            assert_eq!(
                (resp_a["error"]["code"].as_i64(), resp_a["error"]["data"]["code"].as_str()),
                (Some(-32000), Some("stale_session")),
                "{resp_a}"
            );

            let retry = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "retry", "prompt", params.clone()).await;
            assert_eq!(retry["result"]["started"], true, "{retry}");
            assert!(retry["result"].get("duplicate").is_none(), "{retry}");
            while seen.ends < 1 {
                let m = rpc_read(&mut rig.cr).await;
                seen.note(&m);
            }
            let again = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "again", "prompt", params).await;
            assert_eq!(again["result"]["duplicate"], true, "{again}");
            assert_eq!(seen.starts, 1, "the prompt ran once across both sessions");
            finish_rig(rig).await;
        })
        .await;
}

#[tokio::test]
async fn rpc_prompt_is_refused_when_the_same_session_is_reloaded_before_admission() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _guard = HOST_LOCK.lock().await;
            let (mut rig, entered, release) =
                start_race_rig(json!([{ "text": "first" }, { "text": "ran once" }]), 2).await;
            let mut seen = Events::default();
            call_req(&mut rig.cr, &mut rig.cw, &mut seen, "init", "initialize", json!({})).await;
            call_req(
                &mut rig.cr,
                &mut rig.cw,
                &mut seen,
                "sub",
                "events.subscribe",
                json!({ "include": ["turn/started", "turn/completed"] }),
            )
            .await;
            let s1 = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "s1", "session.create", json!({})).await["result"]
                .clone();
            let s1_epoch = rig.host.kernel.event_log().session_identity().1;
            call_req(
                &mut rig.cr,
                &mut rig.cw,
                &mut seen,
                "p0",
                "prompt",
                json!({ "text": "persist me", "wait": true }),
            )
            .await;
            while seen.ends < 1 {
                let m = rpc_read(&mut rig.cr).await;
                seen.note(&m);
            }

            let params = json!({ "text": "run me", "wait": false, "requestId": "req-reloaded" });
            rpc_send(&mut rig.cw, json!({"jsonrpc":"2.0","id":"req-a","method":"prompt","params":params})).await;
            entered.notified().await;

            call_req(&mut rig.cr, &mut rig.cw, &mut seen, "s2", "session.create", json!({})).await;
            let back = call_req(
                &mut rig.cr,
                &mut rig.cw,
                &mut seen,
                "res",
                "session.load",
                json!({ "session_id": s1["session_id"] }),
            )
            .await;
            assert_eq!(back["result"]["session_id"], s1["session_id"], "{back}");
            assert!(back["result"].get("generation").is_none(), "{back}");
            assert_ne!(rig.host.kernel.event_log().session_identity().1, s1_epoch, "{back}");
            seen.starts = 0;
            seen.ends = 0;
            release.notify_one();

            let resp_a = seen.wait_reply(&mut rig.cr, "req-a").await;
            let msg = resp_a["error"]["message"].as_str().unwrap_or_default();
            assert!(msg.contains("session changed"), "{resp_a}");
            assert_eq!(
                (resp_a["error"]["code"].as_i64(), resp_a["error"]["data"]["code"].as_str()),
                (Some(-32000), Some("stale_session")),
                "{resp_a}"
            );

            let retry = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "retry", "prompt", params.clone()).await;
            assert_eq!(retry["result"]["started"], true, "{retry}");
            while seen.ends < 1 {
                let m = rpc_read(&mut rig.cr).await;
                seen.note(&m);
            }
            let again = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "again", "prompt", params).await;
            assert_eq!(again["result"]["duplicate"], true, "{again}");
            assert_eq!(seen.starts, 1, "the prompt ran once");
            finish_rig(rig).await;
        })
        .await;
}

#[tokio::test]
async fn rpc_prompt_is_not_queued_into_a_busy_session_it_was_not_keyed_to() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _guard = HOST_LOCK.lock().await;
            let (mut rig, entered, release) = start_race_rig(
                json!([{ "text": "slow turn ".repeat(200), "delay_ms": 20 }, { "text": "queued reply" }]),
                1,
            )
            .await;
            let mut seen = Events::default();
            call_req(&mut rig.cr, &mut rig.cw, &mut seen, "init", "initialize", json!({})).await;
            call_req(&mut rig.cr, &mut rig.cw, &mut seen, "s1", "session.create", json!({})).await;

            let params = json!({ "text": "follow me", "wait": false, "requestId": "req-busy" });
            rpc_send(&mut rig.cw, json!({"jsonrpc":"2.0","id":"req-a","method":"prompt","params":params})).await;
            entered.notified().await;

            call_req(&mut rig.cr, &mut rig.cw, &mut seen, "s2", "session.create", json!({})).await;
            let busy = call_req(
                &mut rig.cr,
                &mut rig.cw,
                &mut seen,
                "b",
                "prompt",
                json!({ "text": "busy turn", "wait": false }),
            )
            .await;
            assert_eq!(busy["result"]["started"], true, "{busy}");
            release.notify_one();

            let resp_a = seen.wait_reply(&mut rig.cr, "req-a").await;
            let msg = resp_a["error"]["message"].as_str().unwrap_or_default();
            assert!(msg.contains("session changed"), "{resp_a}");
            assert_eq!(
                (resp_a["error"]["code"].as_i64(), resp_a["error"]["data"]["code"].as_str()),
                (Some(-32000), Some("stale_session")),
                "{resp_a}"
            );

            let retry = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "retry", "prompt", params.clone()).await;
            assert_eq!(retry["result"]["queued"], true, "{retry}");
            assert!(retry["result"].get("duplicate").is_none(), "{retry}");
            let again = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "again", "prompt", params).await;
            assert_eq!(again["result"]["duplicate"], true, "{again}");
            let aborted = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "abort", "abort", json!({})).await;
            let drafts = aborted["result"]["cancelled"].as_array().cloned().unwrap_or_default();
            let copies = drafts.iter().filter(|d| d.to_string().contains("follow me")).count();
            assert_eq!(copies, 1, "the follow-up was queued once: {aborted}");
            finish_rig(rig).await;
        })
        .await;
}

#[tokio::test]
async fn rpc_cross_request_agent_start_does_not_forge_started_receipt() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _guard = HOST_LOCK.lock().await;
            let (mut rig, entered, release) = start_race_rig(
                json!([
                    { "text": "B slow ".repeat(300), "delay_ms": 20 },
                    { "text": "unexpected A reply" }
                ]),
                1,
            )
            .await;
            let voter = rig
                .host
                .lua()
                .load(
                    r#"return function(ev)
                        if ev and ev.inbox and ev.inbox.follow then
                            for _, item in ipairs(ev.inbox.follow) do
                                if item.text == "req-A" then
                                    return { decision = "deny", reason = "denied after B started" }
                                end
                            end
                        end
                        return { decision = "allow" }
                    end"#,
                )
                .eval()
                .unwrap();
            let ctx = rig.host.kernel.host_ctx().unwrap();
            let owner = rig.host.kernel.host_owner().unwrap();
            rig.host.kernel.host_voter(&ctx, owner, "session/commit-ready", voter, mare_kernel::HostVoter::default()).unwrap();

            let mut seen = Events::default();
            call_req(&mut rig.cr, &mut rig.cw, &mut seen, "init", "initialize", json!({})).await;
            call_req(
                &mut rig.cr,
                &mut rig.cw,
                &mut seen,
                "sub",
                "events.subscribe",
                json!({ "include": ["item/delta", "turn/completed"] }),
            )
            .await;
            call_req(&mut rig.cr, &mut rig.cw, &mut seen, "s1", "session.new", json!({})).await;

            rpc_send(
                &mut rig.cw,
                json!({"jsonrpc":"2.0","id":"req-a","method":"prompt","params":{ "text": "req-A", "wait": true, "requestId": "req-A-cross" }}),
            )
            .await;
            entered.notified().await;

            let resp_b = call_req(
                &mut rig.cr,
                &mut rig.cw,
                &mut seen,
                "req-b",
                "prompt",
                json!({ "text": "req-B", "wait": false, "requestId": "req-B-cross" }),
            )
            .await;
            assert_eq!(resp_b["result"]["started"], true, "req-B must succeed: {resp_b}");
            while seen.streams < 1 {
                let m = rpc_read(&mut rig.cr).await;
                seen.note(&m);
            }
            release.notify_one();

            let resp_a = seen.wait_reply(&mut rig.cr, "req-a").await;
            assert!(resp_a.get("error").is_some(), "req-A must be rejected: {resp_a}");
            let retry_a = call_req(
                &mut rig.cr,
                &mut rig.cw,
                &mut seen,
                "retry-a",
                "prompt",
                json!({ "text": "req-A", "wait": true, "requestId": "req-A-cross" }),
            )
            .await;
            assert!(
                retry_a.get("error").is_some(),
                "retry of denied req-A must fail, not return forged started receipt: {retry_a}"
            );
            let _ = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "abort", "abort", json!({})).await;
            finish_rig(rig).await;
        })
        .await;
}
