//! Behaviour tests for view-only browser clients watching a TUI-mode host (`Vt` + `RpcRuntime::from_host`).

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use mare_tui::tty::{KeyCode, KeyEvent, Modifiers};
use mlua::{Function, Table, Value};

use super::serve::serve_inner;
use super::tests::{HOST_LOCK, read_reply, rpc_read, rpc_send};
use super::*;
use crate::app::testkit::Vt;

type Reader = BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>;
type Writer = tokio::io::WriteHalf<tokio::io::DuplexStream>;

const SHELL_UI_KEYS: &[&str] = &[
    "print",
    "notify",
    "set_editor",
    "editor_hint",
    "editor_config",
    "set_widget",
    "set_status",
    "working",
    "overlay",
    "flag",
    "frontend",
];

const RESPONDER_UI_KEYS: &[&str] =
    &["select", "input", "confirm", "connected", "can_respond", "editor", "questions", "approve"];

fn turn_script(marker: &str) -> J {
    json!([
        {
            "text": "hello world ",
            "tool_calls": [{
                "name": "bash",
                "arguments": {
                    "command": format!("echo {marker}"),
                    "sandbox_permissions": "all",
                    "justification": "viewer-test"
                }
            }]
        },
        {
            "text": "done"
        }
    ])
}

fn host_opts(cwd: &std::path::Path, mode: mare_plugin::Mode, script: Option<J>, read_only: bool) -> HostOptions {
    let perms = if read_only { json!({ "preset": "read-only" }) } else { json!({ "enabled": false }) };
    let mut plugins = json!({ "permissions": perms, "onboarding": { "enabled": false, "plugins": false } });
    if let Some(s) = script {
        plugins["provider-faux"] = json!({ "script_json": s.to_string() });
    }
    HostOptions {
        cwd: cwd.to_owned(),
        mode,
        config: json!({
            "model": "faux/echo",
            "locale": "en",
            "plugins": plugins,
        }),
        load_init: false,
        project_trusted: true,
        args: json!({ "no_session": true }),
        no_user_plugins: true,
    }
}

async fn connect_viewer(
    rpc: &Rc<RpcRuntime>,
    id_init: u64,
    ask_caps: J,
) -> (Reader, Writer, J, tokio::task::JoinHandle<()>) {
    let (client, server) = tokio::io::duplex(1 << 20);
    let (sr, sw) = tokio::io::split(server);
    let task = tokio::task::spawn_local(serve_inner(
        rpc.clone(),
        sr,
        sw,
        Principal::Viewer,
        false,
        None,
        std::future::pending(),
    ));
    let (cr, mut cw) = tokio::io::split(client);
    let mut cr = BufReader::new(cr);
    rpc_send(
        &mut cw,
        json!({
            "jsonrpc": "2.0",
            "id": id_init,
            "method": "initialize",
            "params": {
                "protocol_version": "3.2",
                "capabilities": ask_caps
            }
        }),
    )
    .await;
    let init = read_reply(&mut cr, id_init).await;
    assert!(init.get("error").is_none(), "initialize failed: {init}");
    (cr, cw, init, task)
}

async fn wait_for_reply_collecting(cr: &mut Reader, id: u64, notifs: &mut Vec<J>) -> J {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(15), rpc_read(cr))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for reply id={id}"));
        if msg["id"] == id {
            return msg;
        }
        notifs.push(msg);
    }
}

async fn close_client(cr: Reader, cw: Writer, task: tokio::task::JoinHandle<()>) {
    drop((cw, cr));
    tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
}

fn snapshot_ui_table(lua: &mlua::Lua, keys: &[&'static str]) -> Vec<(&'static str, Value)> {
    let ui: Table = lua.globals().get::<Table>("mare").unwrap().get("ui").unwrap();
    keys.iter().map(|&k| (k, ui.get::<Value>(k).unwrap())).collect()
}

fn changed_ui_entries(lua: &mlua::Lua, saved: &[(&'static str, Value)]) -> Vec<&'static str> {
    let ui: Table = lua.globals().get::<Table>("mare").unwrap().get("ui").unwrap();
    let check: Function = lua.load("return function(a, b) return rawequal(a, b) end").eval().unwrap();
    saved
        .iter()
        .filter_map(|(k, orig)| {
            let cur: Value = ui.get(*k).unwrap();
            let eq: bool = check.call((orig.clone(), cur)).unwrap();
            (!eq).then_some(*k)
        })
        .collect()
}

fn populate_shell_ui(lua: &mlua::Lua, with_overlay: bool) {
    let overlay_line = if with_overlay { r#"ui.overlay("Help", "overlay-body")"# } else { "" };
    lua.load(format!(
        r#"
        local ui = mare.ui
        ui.set_widget("w1", "above-editor", "widget-text", 1)
        ui.set_status("s1", "left", "status-text", 1, true)
        ui.working("Thinking", "step 1")
        ui.editor_hint("hint-text")
        ui.editor_config({{ placeholder = "ask..." }})
        ui.flag("viewer_flag", true)
        {overlay_line}
        "#
    ))
    .exec()
    .unwrap();
}

fn collect_item_shape(notifs: &[J]) -> (BTreeSet<String>, bool, bool, bool) {
    let mut delta_kinds = BTreeSet::new();
    let mut saw_tool_call = false;
    let mut saw_tool_result = false;
    let mut saw_callback = false;
    for n in notifs {
        if matches!(n["method"].as_str(), Some("approval.request" | "ui.select" | "ui.input" | "ui.confirm")) {
            saw_callback = true;
        }
        if n["method"] != "event" {
            continue;
        }
        let ty = n["params"]["type"].as_str().unwrap_or("");
        let data = &n["params"]["data"];
        match ty {
            "item/started" if data["item"]["type"] == "tool_call" => saw_tool_call = true,
            "item/delta" => {
                delta_kinds.insert(data["kind"].as_str().unwrap_or("?").to_string());
            }
            "item/completed" if data["item"]["type"] == "tool_call" && data["item"].get("result").is_some() => {
                saw_tool_result = true;
            }
            _ => {}
        }
    }
    (delta_kinds, saw_tool_call, saw_tool_result, saw_callback)
}

#[tokio::test]
async fn tui_viewer_gets_snapshot_and_stream_without_touching_terminal() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let mut vt =
                Vt::new(host_opts(dir.path(), mare_plugin::Mode::Tui, Some(turn_script("tui-view-ok")), true), 80, 24)
                    .await
                    .unwrap();
            vt.frame().await;
            vt.wait_startup_settled().await;

            let orig_shell = snapshot_ui_table(vt.host.lua(), SHELL_UI_KEYS);
            let orig_resp = snapshot_ui_table(vt.host.lua(), RESPONDER_UI_KEYS);
            populate_shell_ui(vt.host.lua(), true);
            vt.drain_pending();
            assert!(vt.has_modal(), "overlay must be open on TUI before viewer attaches");

            let rpc = RpcRuntime::from_host(&vt.host).await;
            let sid = vt.host.kernel.event_log().session_identity().0.unwrap_or_default();
            let (mut cr, mut cw, init, task) =
                connect_viewer(&rpc, 1, json!({ "ui": true, "approvals": true, "elicitation": true, "callbacks": true }))
                    .await;
            assert_eq!(
                init["result"]["capabilities"]["callbacks"],
                json!({ "callbacks": false, "ui": false, "approvals": false, "elicitation": false })
            );

            let mut notifs = Vec::new();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{"session_id":sid}}),
            )
            .await;
            assert!(wait_for_reply_collecting(&mut cr, 2, &mut notifs).await.get("error").is_none());

            // Mimic mare-web: omit `responder`, send a smaller `viewport`.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "ui.attach",
                    "params": {
                        "session_id": sid,
                        "takeover": ["working"],
                        "viewport": { "width": 45, "height": 20 }
                    }
                }),
            )
            .await;
            let attach = wait_for_reply_collecting(&mut cr, 3, &mut notifs).await;
            assert!(attach.get("error").is_none(), "viewer ui.attach failed: {attach}");
            assert_eq!(attach["result"]["responder"], false);
            assert_eq!(rpc.viewer_count(), 1);

            // Pre-existing shell state appears in the first snapshot.
            let snap = &attach["result"]["snapshot"];
            assert_eq!(snap["widgets"].as_array().unwrap().len(), 1, "{snap}");
            assert!(
                snap["statuses"].as_array().unwrap().iter().any(|s| s["status_id"] == "s1"),
                "expected s1 in statuses: {snap}"
            );
            assert_eq!(snap["working"]["label"], "Thinking", "{snap}");
            assert_eq!(snap["editor_config"]["placeholder"], "ask...", "{snap}");
            assert_eq!(snap["editor_hint"], "hint-text", "{snap}");
            assert_eq!(snap["overlays"].as_array().unwrap().len(), 1, "{snap}");
            assert_eq!(snap["flags"]["viewer_flag"], true, "{snap}");

            // Every `mare.ui.*` key, `mare.ui.frontend`, and terminal dimensions stay untouched.
            let changed_after = changed_ui_entries(vt.host.lua(), &orig_shell);
            assert!(changed_after.is_empty(), "shell keys changed on attach: {changed_after:?}");
            let changed_resp_after = changed_ui_entries(vt.host.lua(), &orig_resp);
            assert!(changed_resp_after.is_empty(), "resp keys changed on attach: {changed_resp_after:?}");
            assert_eq!(vt.host.ui.width.load(Ordering::Relaxed), 80);
            assert_eq!(vt.host.ui.height.load(Ordering::Relaxed), 24);

            // Close the pre-existing overlay at the terminal so the approval modal is visible.
            vt.frame().await;
            vt.key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE));
            vt.drain_pending();
            assert!(!vt.has_modal(), "Esc should close overlay on TUI");

            // Start a turn directly on the host (viewer cannot submit prompts).
            let submit = vt.host.clone();
            let submit_task = tokio::task::spawn_local(async move {
                let res = submit.invoke_agent_submit("prompt", json!("go"), json!({})).await;
                assert!(res.is_ok(), "invoke_agent_submit failed: {res:?}");
            });

            let mut approval_requested = false;
            let mut approved = false;
            let mut saw_turn_completed = false;
            let mut saw_overlay_closed = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            let mut line = String::new();
            while !saw_turn_completed {
                vt.drain_pending();
                if vt.delayed_modal_count() > 0 {
                    vt.frame().await;
                }
                if approval_requested && !approved && vt.has_modal() {
                    vt.frame().await;
                    vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
                    vt.drain_pending();
                    approved = true;
                }
                line.clear();
                if let Ok(Ok(n)) = tokio::time::timeout(Duration::from_millis(10), cr.read_line(&mut line)).await {
                    assert!(n > 0, "unexpected EOF on viewer stream");
                    let msg: J = serde_json::from_str(&line).unwrap();
                    if msg["method"] == "ui.overlay" && msg["params"]["open"] == false {
                        saw_overlay_closed = true;
                    } else if msg["method"] == "event" {
                        match msg["params"]["type"].as_str() {
                            Some("approval/requested") => approval_requested = true,
                            Some("turn/completed") => saw_turn_completed = true,
                            _ => {}
                        }
                    }
                    notifs.push(msg);
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "TUI viewer turn did not finish (req={approval_requested}, approved={approved}, has_modal={}, turns={}, delayed={}, overlay_closed={saw_overlay_closed}, events={:?})",
                    vt.has_modal(),
                    vt.turns_ended(),
                    vt.delayed_modal_count(),
                    notifs
                        .iter()
                        .map(|m| m["params"]["type"].as_str().or_else(|| m["method"].as_str()).unwrap_or("reply"))
                        .collect::<Vec<_>>()
                );
                tokio::task::yield_now().await;
            }
            submit_task.await.unwrap();
            assert!(approved, "approval modal must have been answered at the terminal");
            assert!(saw_overlay_closed, "closing overlay on TUI must notify viewer");

            let (deltas, saw_tc, saw_tr, saw_cb) = collect_item_shape(&notifs);
            assert!(deltas.contains("text"), "viewer must receive streaming text deltas: {deltas:?}");
            assert!(saw_tc && saw_tr, "viewer must see tool_call start and result");
            assert!(!saw_cb, "viewer must never receive approval/UI responder callbacks");

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":4,"method":"ui.detach","params":{"session_id":sid}})).await;
            assert!(read_reply(&mut cr, 4).await.get("error").is_none());
            assert_eq!(rpc.viewer_count(), 0);
            let pre_close_shell = snapshot_ui_table(vt.host.lua(), SHELL_UI_KEYS);
            close_client(cr, cw, task).await;

            // Only `working` may be re-wrapped by the preset `working_status` plugin during a turn;
            // neither `ui.attach`, `ui.detach`, nor closing the viewer mutates any `mare.ui.*` entry.
            let changed_after = changed_ui_entries(vt.host.lua(), &pre_close_shell);
            assert!(changed_after.is_empty(), "shell keys changed on viewer close: {changed_after:?}");
            let changed_resp_after = changed_ui_entries(vt.host.lua(), &orig_resp);
            assert!(changed_resp_after.is_empty(), "resp keys changed after detach: {changed_resp_after:?}");
            assert_eq!(vt.host.ui.width.load(Ordering::Relaxed), 80);
            assert_eq!(vt.host.ui.height.load(Ordering::Relaxed), 24);

            vt.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn tui_viewer_refuses_responder_and_mutating_methods() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let mut vt = Vt::new(host_opts(dir.path(), mare_plugin::Mode::Tui, None, false), 80, 24).await.unwrap();
            vt.frame().await;
            vt.wait_startup_settled().await;

            let rpc = RpcRuntime::from_host(&vt.host).await;
            let sid = vt.host.kernel.event_log().session_identity().0.unwrap_or_default();
            let (mut cr, mut cw, _init, task) = connect_viewer(&rpc, 1, json!({ "ui": true, "approvals": true })).await;

            let denied_calls: Vec<(&str, J)> = vec![
                ("ui.attach", json!({"session_id": sid, "responder": true})),
                ("ui.close_overlay", json!({"session_id": sid})),
                ("agent.prompt", json!({"session_id": sid, "input": "nope"})),
                ("agent.steer", json!({"session_id": sid, "input": "nope"})),
                ("agent.cancel", json!({"session_id": sid})),
                ("options.set", json!({"session_id": sid, "values": {"locale": "ja"}})),
                ("peer.message", json!({"text": "hi"})),
                ("session.create", json!({})),
                ("session.delete", json!({"session_id": sid})),
                ("commands.run", json!({"command": "/help"})),
                ("fs.read", json!({"path": "Cargo.toml"})),
                ("llm.list_auth_keys", json!({})),
                ("llm.set_model", json!({"session_id": sid, "model": "faux/echo"})),
                ("mcp.get_prompt", json!({"server": "s", "name": "p"})),
                ("ui.render_markdown", json!({"session_id": sid, "document_id": "d1", "source": "# hi"})),
                ("ui.get_markdown", json!({"session_id": sid, "document_id": "d1"})),
                ("terminal.read", json!({"session_id": sid, "terminal_id": "t1"})),
                ("services.register", json!({"name": "x"})),
                ("state.compare_exchange", json!({"key": "k", "expected": null, "value": 1})),
                ("registrations.release", json!({"id": "r1"})),
            ];
            let mut id = 10u64;
            for (method, params) in denied_calls {
                id += 1;
                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).await;
                let reply = read_reply(&mut cr, id).await;
                assert_eq!(reply["error"]["data"]["code"], "denied", "{method} must be denied: {reply}");
                let msg = reply["error"]["message"].as_str().unwrap_or("");
                assert!(msg.contains("view-only"), "{method} denial must explain view-only mode: {reply}");
            }

            let allowed_calls: Vec<(&str, J)> = vec![
                ("status.get", json!({})),
                ("session.list", json!({})),
                ("agent.get", json!({"session_id": sid})),
                ("options.get", json!({"session_id": sid, "keys": ["model"]})),
                ("services.list", json!({})),
                ("events.list", json!({})),
                ("flags.list", json!({})),
                ("theme.get", json!({})),
                ("locale.get", json!({})),
                ("usage.get", json!({"session_id": sid})),
            ];
            for (method, params) in allowed_calls {
                id += 1;
                rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).await;
                let reply = read_reply(&mut cr, id).await;
                assert!(reply.get("error").is_none(), "{method} must stay allowed for viewer: {reply}");
            }

            close_client(cr, cw, task).await;
            vt.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn tui_web_listener_port_taken_and_shutdown_closes_viewer_ws() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let mut vt = Vt::new(host_opts(dir.path(), mare_plugin::Mode::Tui, None, false), 80, 24).await.unwrap();
            vt.frame().await;
            vt.wait_startup_settled().await;
            let rpc = RpcRuntime::from_host(&vt.host).await;

            let blocker = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let busy_addr = blocker.local_addr().unwrap();
            let cfg = json!({ "webserver": { "token": "test-viewer-token", "accept_partial": ["fs_host_protect"] } });
            let err = crate::web::start_tui_webserver(&rpc, &cfg, Some(&busy_addr.to_string()))
                .await
                .err()
                .expect("bound port must fail");
            assert!(err.contains("cannot listen"), "{err}");
            drop(blocker);

            let mut srv = crate::web::start_tui_webserver(&rpc, &cfg, Some("127.0.0.1:0")).await.unwrap();
            let ws_url = format!("{}/rpc?token=test-viewer-token", srv.url().replacen("http://", "ws://", 1));
            let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
            use futures_util::{SinkExt, StreamExt};
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocol_version": "3.2",
                        "capabilities": { "ui": true, "approvals": true }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let init_frame = tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap().unwrap().unwrap();
            let init: J = serde_json::from_str(init_frame.to_text().unwrap()).unwrap();
            assert_eq!(init["result"]["capabilities"]["callbacks"]["ui"], false);
            assert_eq!(init["result"]["capabilities"]["callbacks"]["approvals"], false);

            // Shutdown closes active viewer WebSocket connections cleanly.
            srv.shutdown().await;
            let closed = tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap();
            assert!(
                matches!(closed, None | Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_)))),
                "expected close after shutdown, got {closed:?}"
            );

            vt.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn tui_viewer_local_path_image_does_not_fail_or_leak_and_survives_reload() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let mut vt = Vt::new(host_opts(dir.path(), mare_plugin::Mode::Tui, None, false), 80, 24).await.unwrap();
            vt.frame().await;
            vt.wait_startup_settled().await;

            let rpc = RpcRuntime::from_host(&vt.host).await;
            let sid = vt.host.kernel.event_log().session_identity().0.unwrap_or_default();
            let (mut cr, mut cw, _init, task) = connect_viewer(&rpc, 1, json!({})).await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":false}}),
            )
            .await;
            assert!(read_reply(&mut cr, 2).await.get("error").is_none());

            // Local path image must succeed on TUI and never leak the path onto the wire.
            vt.host
                .lua()
                .load(r#"mare.ui.overlay("LocalImg", { type = "image", path = "/secret/local/path.png" })"#)
                .exec()
                .unwrap();
            vt.drain_pending();
            let msg = tokio::time::timeout(Duration::from_secs(5), rpc_read(&mut cr)).await.unwrap();
            assert!(!msg.to_string().contains("/secret/local/path.png"), "local image path leaked: {msg}");

            // Full reload keeps the non-wrapping mirror active.
            let _ = vt.host.reload_all().await.unwrap();
            vt.host.lua().load(r#"mare.ui.set_status("after_reload", "left", "still-here", 1, false)"#).exec().unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let mut saw_status = false;
            while !saw_status {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr)).await.unwrap();
                if m["method"] == "ui.status" && m["params"]["status_id"] == "after_reload" {
                    saw_status = true;
                }
                assert!(tokio::time::Instant::now() < deadline, "did not see post-reload status");
            }

            close_client(cr, cw, task).await;
            vt.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn tui_web_listener_serves_plugin_assets_and_enforces_get_head_routes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let ui_dir = dir.path().join("ui-dist");
            std::fs::create_dir_all(&ui_dir).unwrap();
            std::fs::write(ui_dir.join("index.html"), "<!doctype html><h1>PLUGIN_UI_OK</h1>").unwrap();

            let mut vt = Vt::new(host_opts(dir.path(), mare_plugin::Mode::Tui, None, false), 80, 24).await.unwrap();
            vt.frame().await;
            vt.wait_startup_settled().await;

            // Register directly on host.web (the exact registry plugins write into).
            vt.host
                .web
                .register_assets(mare_host::web_registry::RegisterAssetsArgs {
                    prefix: "/ui",
                    dir: &ui_dir,
                    root_guard: None,
                    index: Some("index.html"),
                    fallback: None,
                    host_id: vt.host.instance_id,
                    owner_session_id: std::rc::Rc::new(std::cell::RefCell::new(None)),
                    plugin: Some("demo-ui".into()),
                    declarative: false,
                })
                .unwrap();
            let handler: mare_host::web_registry::RouteCallback = std::rc::Rc::new(|req| {
                Box::pin(async move {
                    Ok(mare_host::web_registry::WebRouteResponse {
                        status: 200,
                        headers: std::collections::BTreeMap::new(),
                        body: format!("ROUTE_{}", req.method),
                    })
                })
            });
            vt.host
                .web
                .register_route(
                    "ANY",
                    "/api/demo",
                    vt.host.instance_id,
                    std::rc::Rc::new(std::cell::RefCell::new(None)),
                    Some("demo-ui".into()),
                    handler,
                )
                .unwrap();

            let rpc = RpcRuntime::from_host(&vt.host).await;
            assert!(
                std::rc::Rc::ptr_eq(&vt.host.web, rpc.manager.web()),
                "single-host orchestrator must share host.web"
            );
            let cfg =
                json!({ "webserver": { "token": "test-viewer-token", "accept_partial": ["fs_host_protect"] } });
            let mut srv = crate::web::start_tui_webserver(&rpc, &cfg, Some("127.0.0.1:0")).await.unwrap();
            let addr = srv.addr;
            async fn raw_http(
                addr: std::net::SocketAddr,
                method: &str,
                path: &str,
                cookie: Option<&str>,
            ) -> (u16, Option<String>, String) {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                let cookie_hdr = cookie.map(|c| format!("Cookie: {c}\r\n")).unwrap_or_default();
                let req = format!(
                    "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{cookie_hdr}Connection: close\r\nContent-Length: 0\r\n\r\n"
                );
                stream.write_all(req.as_bytes()).await.unwrap();
                let mut buf = String::new();
                stream.read_to_string(&mut buf).await.unwrap();
                let (hdrs, body) = buf.split_once("\r\n\r\n").unwrap_or((&buf, ""));
                let status: u16 =
                    hdrs.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("0").parse().unwrap_or(0);
                let set_cookie = hdrs.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("set-cookie")
                        .then(|| v.trim().split(';').next().unwrap_or("").to_owned())
                });
                (status, set_cookie, body.to_owned())
            }

            let (st, cookie, body) = raw_http(addr, "GET", "/ui/?token=test-viewer-token", None).await;
            assert_eq!(st, 303, "{body}");
            let cookie = cookie.expect("session cookie");

            let (st, _, body) = raw_http(addr, "GET", "/ui/", Some(&cookie)).await;
            assert_eq!(st, 200, "{body}");
            assert!(body.contains("PLUGIN_UI_OK"), "{body}");

            let (st, _, body) = raw_http(addr, "GET", "/api/demo", Some(&cookie)).await;
            assert_eq!(st, 200, "{body}");
            assert_eq!(body, "ROUTE_GET");

            let (st, _, body) = raw_http(addr, "POST", "/api/demo", Some(&cookie)).await;
            assert_eq!(st, 403, "{body}");
            assert!(body.contains("view-only"), "{body}");

            srv.shutdown().await;
            vt.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn tui_web_off_during_on_and_editor_sync_stay_truthful() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let mut vt = Vt::new(host_opts(dir.path(), mare_plugin::Mode::Tui, None, false), 80, 24).await.unwrap();
            vt.frame().await;
            vt.wait_startup_settled().await;

            // Fire `on` and immediately `off` concurrently; after `off` returns nothing may be listening.
            let (on_tx, on_rx) = tokio::sync::oneshot::channel();
            let (off_tx, off_rx) = tokio::sync::oneshot::channel();
            let (st_tx, st_rx) = tokio::sync::oneshot::channel();
            vt.host.ui.send(mare_shared::ui::UiCmd::WebControl {
                action: mare_shared::ui::WebControlAction::On,
                reply: on_tx,
            });
            vt.host.ui.send(mare_shared::ui::UiCmd::WebControl {
                action: mare_shared::ui::WebControlAction::Off,
                reply: off_tx,
            });
            let off_reply = tokio::select! {
                r = off_rx => r.unwrap(),
                _ = async {
                    vt.run_production_loop_for(Duration::from_secs(2)).await;
                    std::future::pending::<()>().await
                } => unreachable!(),
            };
            assert!(!off_reply.running, "off reply must report not running: {off_reply:?}");
            let _ = tokio::time::timeout(Duration::from_secs(2), on_rx).await;
            vt.run_production_loop_for(Duration::from_millis(200)).await;

            vt.host.ui.send(mare_shared::ui::UiCmd::WebControl {
                action: mare_shared::ui::WebControlAction::Status,
                reply: st_tx,
            });
            let status_reply = tokio::select! {
                r = st_rx => r.unwrap(),
                _ = async {
                    vt.run_production_loop_for(Duration::from_secs(2)).await;
                    std::future::pending::<()>().await
                } => unreachable!(),
            };
            assert!(!status_reply.running, "listener must stay stopped after on+off race: {status_reply:?}");

            // Editor state must stay accurate after set_editor followed by user edits while detached and attached.
            vt.host.lua().load(r#"mare.ui.set_editor("X")"#).exec().unwrap();
            vt.frame().await;
            vt.key(KeyEvent::new(KeyCode::Backspace, Modifiers::NONE));
            vt.type_str("edited");
            vt.frame().await;

            let rpc = RpcRuntime::from_host(&vt.host).await;
            let sid = vt.host.kernel.event_log().session_identity().0.unwrap_or_default();
            let (mut cr, mut cw, _init, task) = connect_viewer(&rpc, 1, json!({})).await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":false}}),
            )
            .await;
            let att = read_reply(&mut cr, 2).await;
            assert_eq!(att["result"]["snapshot"]["editor_state"]["text"], "edited", "{att}");

            vt.type_str("!");
            vt.frame().await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let mut saw_live_editor = false;
            while !saw_live_editor {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr)).await.unwrap();
                if m["method"] == "ui.editor_state" && m["params"]["text"] == "edited!" {
                    saw_live_editor = true;
                }
                assert!(tokio::time::Instant::now() < deadline, "did not see live editor_state update");
            }

            // A viewer that attaches while the terminal is in shell mode is told so.
            for _ in "edited!".chars() {
                vt.key(KeyEvent::new(KeyCode::Backspace, Modifiers::NONE));
            }
            vt.type_str("!ls");
            vt.frame().await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"ui.attach","params":{"session_id":sid,"responder":false}}),
            )
            .await;
            let att = read_reply(&mut cr, 3).await;
            assert_eq!(att["result"]["snapshot"]["editor_state"]["shell_mode"], true, "{att}");

            close_client(cr, cw, task).await;
            vt.shutdown().await;
        })
        .await;
}
