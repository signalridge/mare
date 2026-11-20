use super::serve::serve_manager;
use super::tests::{HOST_LOCK, rpc_read, rpc_send};
use super::*;

async fn read_reply(cr: &mut (impl AsyncBufReadExt + Unpin), id: i64) -> J {
    loop {
        let msg = rpc_read(cr).await;
        if msg["id"] == id {
            return msg;
        }
    }
}

async fn setup_c9_rpc(
    ui_cap: bool,
) -> (
    tempfile::TempDir,
    tokio::sync::MutexGuard<'static, ()>,
    Rc<RpcRuntime>,
    BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
    tokio::task::JoinHandle<()>,
    String,
) {
    let host_guard = HOST_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let opts = mare_host::HostOptions {
        cwd: dir.path().to_owned(),
        mode: mare_plugin::Mode::Rpc,
        config: json!({
            "model": "faux/echo",
            "plugins": { "permissions": { "enabled": false } }
        }),
        load_init: false,
        project_trusted: true,
        args: json!({ "no_session": true }),
        no_user_plugins: true,
    };
    let manager = mare_host::HostManager::new();
    let rt = manager.create_session(opts.clone()).await.unwrap();
    let sid = rt.session_id.clone();
    let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(sid.clone()), false);

    let (client, server) = tokio::io::duplex(131072);
    let (sr, sw) = tokio::io::split(server);
    let task = tokio::task::spawn_local(serve_manager(rpc.clone(), sr, sw, true, None, std::future::pending()));
    let (cr, mut cw) = tokio::io::split(client);
    let mut cr = BufReader::new(cr);

    rpc_send(
        &mut cw,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "capabilities": { "ui": ui_cap, "hooks": true }
            }
        }),
    )
    .await;
    let init = read_reply(&mut cr, 1).await;
    assert!(init.get("error").is_none(), "{init}");
    (dir, host_guard, rpc, cr, cw, task, sid)
}

#[tokio::test]
async fn c9_3_wire_node_trees_roundtrip_and_reject_paths_closures_and_oversized_images() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, cw, task, sid) = setup_c9_rpc(true).await;
            let rt = rpc.manager.session(&sid).unwrap();
            rt.host
                .lua()
                .load(
                    r##"
                    local ui = mare.ui
                    local tree = ui.Split(
                        ui.Block(ui.List({ ui.Line({ ui.Span("item-1"):bold() }) }, { selected = 1 }), { title = "Left" }),
                        ui.Frames({ ui.Line("f1"), ui.Line("f2") }, 120),
                        { ratio = 0.4 }
                    )
                    ui.set_widget("rich", "above-editor", tree, 5)
                    ui.set_status("st", "right", ui.Line({ ui.Span("ok"):fg("#00ff00") }), 1, true)
                    ui.overlay("Help", ui.Block({ ui.Line("body") }, { title = "Title" }))
                    ui.print(ui.Markdown("hello **world**"))
                    ui.set_widget("img", "above-editor", {
                        type = "image",
                        bytes = "\137PNG\r\n",
                        path = "/secret/local.png",
                        max_rows = 4,
                        max_cols = 8
                    }, 6)
                "##,
                )
                .exec()
                .unwrap();

            let mut saw_widget = false;
            let mut saw_status = false;
            let mut saw_overlay = false;
            let mut saw_img = false;
            for _ in 0..20 {
                let msg = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr)).await.unwrap();
                match msg["method"].as_str() {
                    Some("ui.widget") if msg["params"]["id"] == "rich" => {
                        let node = &msg["params"]["node"];
                        assert_eq!(node["type"], "split", "{msg}");
                        assert_eq!(node["left"]["type"], "block", "{msg}");
                        assert_eq!(node["left"]["child"]["type"], "list", "{msg}");
                        assert_eq!(node["right"]["type"], "frames", "{msg}");
                        assert_eq!(msg["params"]["session_id"], sid);
                        saw_widget = true;
                    }
                    Some("ui.status") if msg["params"]["id"] == "st" => {
                        assert_eq!(msg["params"]["node"]["type"], "line", "{msg}");
                        assert_eq!(msg["params"]["node"]["spans"][0]["text"], "ok", "{msg}");
                        saw_status = true;
                    }
                    Some("ui.overlay") if msg["params"]["title"] == "Help" => {
                        assert_eq!(msg["params"]["open"], true);
                        assert_eq!(msg["params"]["node"]["type"], "block", "{msg}");
                        saw_overlay = true;
                    }
                    Some("ui.widget") if msg["params"]["id"] == "img" => {
                        let node = &msg["params"]["node"];
                        assert_eq!(node["type"], "image", "{msg}");
                        assert!(node["data"].as_str().is_some(), "expected base64 data: {msg}");
                        assert!(node.get("path").is_none() && node.get("bytes").is_none(), "{msg}");
                        saw_img = true;
                    }
                    _ => {}
                }
                if saw_widget && saw_status && saw_overlay && saw_img {
                    break;
                }
            }
            assert!(saw_widget && saw_status && saw_overlay && saw_img);

            // Deterministically reject local-only image paths, closures, and > 8 MiB images.
            let bad_path = rt
                .host
                .lua()
                .load(r#"mare.ui.set_widget("bad", "above-editor", { type = "image", path = "/etc/passwd" })"#)
                .exec();
            assert!(bad_path.is_err());
            let bad_fn = rt
                .host
                .lua()
                .load(r#"mare.ui.set_widget("bad2", "above-editor", { type = "line", fn = function() end })"#)
                .exec();
            assert!(bad_fn.is_err());
            let bad_big = rt
                .host
                .lua()
                .load(r#"mare.ui.set_widget("bad3", "above-editor", { type = "image", bytes = string.rep("a", 8 * 1024 * 1024 + 1) })"#)
                .exec();
            assert!(bad_big.is_err());

            let _ = &cw;
            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn c9_4_and_5_ui_attach_recovers_shell_takes_over_components_and_detaches_cleanly() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, cr1, cw1, task1, sid) = setup_c9_rpc(true).await;
            let rt = rpc.manager.session(&sid).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    mare.ui.set_widget("w_persist", "above-editor", mare.ui.Line("saved widget"), 1)
                    mare.ui.editor_hint("draft hint")
                    mare.ui.editor_config({ prompt = ">>" })
                    mare.ui.working("thinking", "step 1", { background = true })
                "#,
                )
                .exec()
                .unwrap();

            // Connect a second frontend that attaches with takeover + new viewport, replacing responder.
            let (client2, server2) = tokio::io::duplex(131072);
            let (sr2, sw2) = tokio::io::split(server2);
            let task2 = tokio::task::spawn_local(serve_manager(rpc.clone(), sr2, sw2, true, None, std::future::pending()));
            let (cr2, mut cw2) = tokio::io::split(client2);
            let mut cr2 = BufReader::new(cr2);
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"ui":false}}})).await;
            assert!(read_reply(&mut cr2, 1).await.get("error").is_none());

            // Reject invalid takeover name.
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"takeover":["widget:"]}})).await;
            assert_eq!(read_reply(&mut cr2, 2).await["error"]["code"], -32602);

            rpc_send(
                &mut cw2,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "ui.attach",
                    "params": {
                        "session_id": sid,
                        "responder": true,
                        "takeover": ["working", "widget:*", "editor"],
                        "viewport": { "width": 120, "height": 42, "supportsImages": true }
                    }
                }),
            )
            .await;
            let attached = read_reply(&mut cr2, 3).await;
            assert_eq!(attached["result"]["ok"], true, "{attached}");
            assert_eq!(attached["result"]["responder"], true);
            let snap = &attached["result"]["snapshot"];
            assert_eq!(snap["widgets"][0]["id"], "w_persist", "{snap}");
            assert_eq!(snap["widgets"][0]["node"]["spans"][0], "saved widget", "{snap}");
            assert_eq!(snap["editorHint"], "draft hint", "{snap}");
            assert_eq!(snap["editorConfig"]["prompt"], ">>", "{snap}");
            assert_eq!(snap["working"]["label"], "thinking", "{snap}");

            // Triggering working/widget now emits `ui.component.update` to taking-over conn2, not conn1.
            rt.host.lua().load(r#"mare.ui.working("running", "tool", {})"#).exec().unwrap();
            let mut saw_takeover = false;
            for _ in 0..8 {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr2)).await.unwrap();
                if m["method"] == "ui.component.update" && m["params"]["component"] == "working" {
                    assert_eq!(m["params"]["payload"]["label"], "running", "{m}");
                    saw_takeover = true;
                    break;
                }
            }
            assert!(saw_takeover);

            // `ui.invalidate` triggers resize / redraw.
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":4,"method":"ui.invalidate","params":{"session_id":sid,"viewport":{"width":90,"height":30}}}),
            )
            .await;
            assert_eq!(read_reply(&mut cr2, 4).await["result"]["ok"], true);
            assert_eq!(rt.host.ui.width.load(std::sync::atomic::Ordering::Relaxed), 90);

            // `ui.detach` releases AnswererSlot cleanly.
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":5,"method":"ui.detach","params":{"session_id":sid}})).await;
            assert_eq!(read_reply(&mut cr2, 5).await["result"]["ok"], true);
            assert!(rt.host.answerer.holder().is_none());

            // Peer connection cannot claim responder lease (`permission_denied`).
            let (p_cli, p_srv) = tokio::io::duplex(65536);
            let (psr, psw) = tokio::io::split(p_srv);
            let ptask = tokio::task::spawn_local(serve_manager(rpc.clone(), psr, psw, false, Some(1234), std::future::pending()));
            let (pcr, mut pcw) = tokio::io::split(p_cli);
            let mut pcr = BufReader::new(pcr);
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}})).await;
            assert!(read_reply(&mut pcr, 1).await.get("error").is_none());
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
            let perr = read_reply(&mut pcr, 2).await;
            assert!(perr["error"].is_object(), "{perr}");

            drop(pcw);
            drop(pcr);
            drop(cw2);
            drop(cr2);
            drop(cw1);
            drop(cr1);
            tokio::time::timeout(Duration::from_secs(5), ptask).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(5), task2).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn c9_6a_and_6b_keymap_and_editor_sync_lifecycle() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, sid) = setup_c9_rpc(true).await;
            let rt = rpc.manager.session(&sid).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    DECLINED_COUNT = 0
                    INVOKED = 0
                    mare.keymap.action("test.decline", function()
                        DECLINED_COUNT = DECLINED_COUNT + 1
                        return false
                    end)
                    mare.keymap.action("test.accept", function(ev)
                        INVOKED = INVOKED + 1
                        LAST_KEY = ev.key
                        return true
                    end)
                "#,
                )
                .exec()
                .unwrap();

            // `keymap.snapshot` lists core + Lua actions and contexts.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":10,"method":"keymap.snapshot","params":{"session_id":sid}})).await;
            let snap = read_reply(&mut cr, 10).await;
            assert!(snap["result"]["contexts"].as_array().unwrap().iter().any(|c| c["name"] == "editor"), "{snap}");
            assert!(snap["result"]["actions"].as_array().unwrap().iter().any(|a| a["name"] == "test.accept"), "{snap}");

            // Reserved `ctrl+c` binding is rejected.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":11,"method":"keymap.set","params":{"session_id":sid,"context":"editor","key":"ctrl+c","action":"interrupt"}}),
            )
            .await;
            assert_eq!(read_reply(&mut cr, 11).await["error"]["code"], -32602);

            // Set fallback (`global`) and declining top (`editor`) bindings on F6 and invoke by key.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":12,"method":"keymap.set","params":{"session_id":sid,"context":"global","key":"<F6>","action":"test.accept"}}),
            )
            .await;
            assert_eq!(read_reply(&mut cr, 12).await["result"]["ok"], true);
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":13,"method":"keymap.set","params":{"session_id":sid,"context":"editor","key":"<F6>","action":"test.decline"}}),
            )
            .await;
            assert_eq!(read_reply(&mut cr, 13).await["result"]["ok"], true);

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":14,"method":"keymap.invoke","params":{"session_id":sid,"context":"editor","key":"<F6>"}}),
            )
            .await;
            let inv = read_reply(&mut cr, 14).await;
            assert_eq!(inv["result"]["handled"], true, "{inv}");
            assert_eq!(inv["result"]["context"], "global", "{inv}");
            assert_eq!(inv["result"]["action"], "test.accept", "{inv}");

            // Editor sync: `ui.editor_input`, `set_editor { keep_draft = true, prepend = true }`, local path rejection, and `external_editor`.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":20,"method":"ui.editor_input","params":{"session_id":sid,"text":"hello draft","cursor":5,"shellMode":true,"imageMarkers":["[Image #1]"]}}),
            )
            .await;
            let ed = read_reply(&mut cr, 20).await;
            assert_eq!(ed["result"]["text"], "hello draft", "{ed}");
            assert_eq!(ed["result"]["cursor"], 5, "{ed}");

            // Reject local filesystem path in `imageMarkers`.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":21,"method":"ui.editor_input","params":{"session_id":sid,"text":"x","imageMarkers":["/home/secret.png"]}}),
            )
            .await;
            assert_eq!(read_reply(&mut cr, 21).await["error"]["code"], -32602);

            // `keep_draft = true` keeps non-empty buffer; `prepend = true` prepends cleanly.
            rt.host.lua().load(r#"mare.ui.set_editor("ignored", { keep_draft = true })"#).exec().unwrap();
            assert!(!rt.host.shell.editor_is_empty());
            rt.host.lua().load(r#"mare.ui.set_editor("prefix", { prepend = true })"#).exec().unwrap();

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":22,"method":"ui.external_editor","params":{"session_id":sid,"action":"start"}})).await;
            let st = read_reply(&mut cr, 22).await;
            assert_eq!(st["result"]["running"], true, "{st}");
            assert_eq!(st["result"]["text"], "prefix\n\nhello draft", "{st}");

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":23,"method":"ui.external_editor","params":{"session_id":sid,"action":"commit","text":"final text"}})).await;
            let cm = read_reply(&mut cr, 23).await;
            assert_eq!(cm["result"]["running"], false, "{cm}");
            assert_eq!(cm["result"]["text"], "final text", "{cm}");

            // `ui.editor_submit` submits current draft and clears editor buffer.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":24,"method":"ui.editor_submit","params":{"session_id":sid}})).await;
            let sub = read_reply(&mut cr, 24).await;
            assert_eq!(sub["result"]["ok"], true, "{sub}");
            assert!(rt.host.shell.editor_is_empty());

            // Detaching removes connection-owned runtime keymap handles (`<F6>` goes away).
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":25,"method":"ui.detach","params":{"session_id":sid}})).await;
            assert_eq!(read_reply(&mut cr, 25).await["result"]["ok"], true);
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":26,"method":"keymap.invoke","params":{"session_id":sid,"context":"editor","key":"<F6>"}})).await;
            let after = read_reply(&mut cr, 26).await;
            assert_eq!(after["result"]["handled"], false, "{after}");

            let _ = &cw;
            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}
