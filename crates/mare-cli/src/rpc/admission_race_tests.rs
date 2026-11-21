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
                "turn/started" => self.starts += 1,
                "turn/completed" => self.ends += 1,
                "item/delta" => self.streams += 1,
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
async fn rpc_prompt_session_hold_blocks_concurrent_session_switch() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _guard = HOST_LOCK.lock().await;
            let (mut rig, entered, release) = start_race_rig(json!([{ "text": "ran once" }]), 1).await;
            let mut seen = Events::default();
            let init =
                call_req(&mut rig.cr, &mut rig.cw, &mut seen, "init", "initialize", json!({"protocol_version": "3.0"}))
                    .await;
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

            let params = json!({ "session_id": old_id, "input": "run me", "request_id": "req-session-hold" });
            rpc_send(&mut rig.cw, json!({"jsonrpc":"2.0","id":"req-a","method":"agent.prompt","params":params})).await;
            entered.notified().await;

            // SessionHold prevents concurrent session switch/load while agent.prompt is paused in flight.
            let switch_busy = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "snew2", "session.create", json!({})).await;
            assert_eq!(switch_busy["error"]["data"]["code"], "busy", "{switch_busy}");
            release.notify_one();

            let resp_a = seen.wait_reply(&mut rig.cr, "req-a").await;
            assert_eq!(resp_a["result"]["status"], "started", "{resp_a}");
            while seen.ends < 1 {
                let m = rpc_read(&mut rig.cr).await;
                seen.note(&m);
            }
            let again = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "again", "agent.prompt", params).await;
            assert_eq!(again["result"]["duplicate"], true, "{again}");
            assert_eq!(seen.starts, 1, "the prompt ran once");
            let switched = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "snew3", "session.create", json!({})).await;
            assert_ne!(switched["result"]["session_id"].as_str(), Some(old_id.as_str()), "{switched}");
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
            call_req(&mut rig.cr, &mut rig.cw, &mut seen, "init", "initialize", json!({"protocol_version": "3.0"})).await;
            call_req(
                &mut rig.cr,
                &mut rig.cw,
                &mut seen,
                "sub",
                "events.subscribe",
                json!({ "include": ["item/delta", "turn/completed"] }),
            )
            .await;
            let s1 = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "s1", "session.create", json!({})).await;
            let sid = s1["result"]["session_id"].as_str().unwrap().to_string();

            rpc_send(
                &mut rig.cw,
                json!({"jsonrpc":"2.0","id":"req-a","method":"agent.prompt","params":{ "session_id": sid, "input": "req-A", "when_busy": "queue", "request_id": "req-A-cross" }}),
            )
            .await;
            entered.notified().await;

            let resp_b = call_req(
                &mut rig.cr,
                &mut rig.cw,
                &mut seen,
                "req-b",
                "agent.prompt",
                json!({ "session_id": sid, "input": "req-B", "request_id": "req-B-cross" }),
            )
            .await;
            assert_eq!(resp_b["result"]["status"], "started", "req-B must succeed: {resp_b}");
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
                "agent.prompt",
                json!({ "session_id": sid, "input": "req-A", "when_busy": "queue", "request_id": "req-A-cross" }),
            )
            .await;
            assert!(
                retry_a.get("error").is_some(),
                "retry of denied req-A must fail, not return forged started receipt: {retry_a}"
            );
            let _ = call_req(&mut rig.cr, &mut rig.cw, &mut seen, "abort", "agent.cancel", json!({ "session_id": sid })).await;
            finish_rig(rig).await;
        })
        .await;
}
