use super::serve::serve_manager;
use super::tests::{EnvGuard, HOST_LOCK, read_reply, rpc_read, rpc_send};
use super::*;

async fn setup_rpc(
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
    mare_shared::ui::install_hooks(mare_tui::hooks());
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
                "protocol_version": "3.0",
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
async fn wire_node_trees_roundtrip_and_reject_paths_closures_and_oversized_images() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, cw, task, sid) = setup_rpc(true).await;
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
            let mut saw_print = false;
            for _ in 0..30 {
                let msg = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr)).await.unwrap();
                match msg["method"].as_str() {
                    Some("event") if msg["params"]["type"] == "ui/print" => {
                        let data = &msg["params"]["data"];
                        assert_eq!(data["node"]["type"], "markdown", "{msg}");
                        assert_eq!(data["node"]["text"], "hello **world**", "{msg}");
                        saw_print = true;
                    }
                    Some("ui.widget") if msg["params"]["widget_id"] == "rich" => {
                        let node = &msg["params"]["node"];
                        assert_eq!(node["type"], "split", "{msg}");
                        assert_eq!(node["left"]["type"], "block", "{msg}");
                        assert_eq!(node["left"]["child"]["type"], "list", "{msg}");
                        assert_eq!(node["right"]["type"], "frames", "{msg}");
                        assert_eq!(msg["params"]["session_id"], sid);
                        saw_widget = true;
                    }
                    Some("ui.status") if msg["params"]["status_id"] == "st" => {
                        assert_eq!(msg["params"]["node"]["type"], "line", "{msg}");
                        assert_eq!(msg["params"]["node"]["spans"][0]["text"], "ok", "{msg}");
                        saw_status = true;
                    }
                    Some("ui.overlay") if msg["params"]["title"] == "Help" => {
                        assert_eq!(msg["params"]["open"], true);
                        assert_eq!(msg["params"]["node"]["type"], "block", "{msg}");
                        saw_overlay = true;
                    }
                    Some("ui.widget") if msg["params"]["widget_id"] == "img" => {
                        let node = &msg["params"]["node"];
                        assert_eq!(node["type"], "image", "{msg}");
                        assert!(node["data"].as_str().is_some(), "expected base64 data: {msg}");
                        assert!(node.get("path").is_none() && node.get("bytes").is_none(), "{msg}");
                        saw_img = true;
                    }
                    _ => {}
                }
                if saw_widget && saw_status && saw_overlay && saw_img && saw_print {
                    break;
                }
            }
            assert!(saw_widget && saw_status && saw_overlay && saw_img && saw_print);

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
async fn ui_attach_recovers_shell_takes_over_components_and_detaches_cleanly() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, cr1, cw1, task1, sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&sid).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    mare.ui.set_widget("w_persist", "above-editor", mare.ui.Line("saved widget"), 1)
                    mare.ui.editor_hint("draft hint")
                    mare.ui.editor_config({ prompt = ">>" })
                    mare.ui.editor_config({ suggestion = "next step" })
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
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version": "3.0", "capabilities":{"ui":false}}})).await;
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
                        "viewport": { "width": 120, "height": 42, "supports_images": true }
                    }
                }),
            )
            .await;
            let attached = read_reply(&mut cr2, 3).await;
            assert_eq!(attached["result"]["session_id"], sid, "{attached}");
            assert!(attached["result"].get("ok").is_none(), "must not emit ok: bool: {attached}");
            assert_eq!(attached["result"]["responder"], true);
            let snap = &attached["result"]["snapshot"];
            assert_eq!(snap["widgets"][0]["widget_id"], "w_persist", "{snap}");
            assert_eq!(snap["widgets"][0]["node"]["spans"][0], "saved widget", "{snap}");
            assert_eq!(snap["editor_hint"], "draft hint", "{snap}");
            assert_eq!(snap["editor_config"]["prompt"], ">>", "{snap}");
            assert_eq!(snap["editor_config"]["suggestion"], "next step", "{snap}");
            assert_eq!(snap["working"]["label"], "thinking", "{snap}");

            // Triggering working/widget now emits `ui/component-updated` to taking-over conn2, not conn1.
            rt.host.lua().load(r#"mare.ui.working("running", "tool", {})"#).exec().unwrap();
            let mut saw_takeover = false;
            for _ in 0..8 {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr2)).await.unwrap();
                if m["method"] == "ui/component-updated" && m["params"]["component"] == "working" {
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
            let inv_rep = read_reply(&mut cr2, 4).await;
            assert!(inv_rep.get("error").is_none(), "{inv_rep}");
            assert_eq!(rt.host.ui.width.load(std::sync::atomic::Ordering::Relaxed), 90);

            // `ui.detach` releases AnswererSlot cleanly.
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":5,"method":"ui.detach","params":{"session_id":sid}})).await;
            let det_rep = read_reply(&mut cr2, 5).await;
            assert_eq!(det_rep["result"]["session_id"], sid, "{det_rep}");
            assert!(rt.host.answerer.holder().is_none());

            // Peer connection cannot claim UI attach (`-32601` MethodNotFound on Primary-only method).
            let (p_cli, p_srv) = tokio::io::duplex(65536);
            let (psr, psw) = tokio::io::split(p_srv);
            let ptask = tokio::task::spawn_local(serve_manager(rpc.clone(), psr, psw, false, Some(1234), std::future::pending()));
            let (pcr, mut pcw) = tokio::io::split(p_cli);
            let mut pcr = BufReader::new(pcr);
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version": "3.0", "capabilities":{}}})).await;
            assert!(read_reply(&mut pcr, 1).await.get("error").is_none());
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
            let perr = read_reply(&mut pcr, 2).await;
            assert_eq!(perr["error"]["code"], -32601, "{perr}");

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
async fn keymap_and_editor_sync_lifecycle() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, sid) = setup_rpc(true).await;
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

            // `ui.get_keymap` lists core + Lua actions and contexts.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":10,"method":"ui.get_keymap","params":{"session_id":sid}})).await;
            let snap = read_reply(&mut cr, 10).await;
            assert!(snap["result"]["contexts"].as_array().unwrap().iter().any(|c| c["name"] == "editor"), "{snap}");
            assert!(snap["result"]["actions"].as_array().unwrap().iter().any(|a| a["name"] == "test.accept"), "{snap}");

            // Reserved `ctrl+c` binding is rejected.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":11,"method":"ui.set_keymap","params":{"session_id":sid,"context":"editor","key":"ctrl+c","action":"interrupt"}}),
            )
            .await;
            assert_eq!(read_reply(&mut cr, 11).await["error"]["code"], -32602);

            // Set fallback (`global`) and declining top (`editor`) bindings on F6 and invoke by key.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":12,"method":"ui.set_keymap","params":{"session_id":sid,"context":"global","key":"<F6>","action":"test.accept"}}),
            )
            .await;
            let set1 = read_reply(&mut cr, 12).await;
            assert!(set1["result"]["registration_id"].as_str().is_some(), "{set1}");
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":13,"method":"ui.set_keymap","params":{"session_id":sid,"context":"editor","key":"<F6>","action":"test.decline"}}),
            )
            .await;
            let set2 = read_reply(&mut cr, 13).await;
            assert!(set2["result"]["registration_id"].as_str().is_some(), "{set2}");

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":14,"method":"ui.call_keymap","params":{"session_id":sid,"context":"editor","key":"<F6>"}}),
            )
            .await;
            let inv = read_reply(&mut cr, 14).await;
            assert_eq!(inv["result"]["handled"], true, "{inv}");
            assert_eq!(inv["result"]["context"], "global", "{inv}");
            assert_eq!(inv["result"]["action"], "test.accept", "{inv}");

            // `ui.delete_keymap` handles key sequences (`<C-x>g`) and errors when missing.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":15,"method":"ui.set_keymap","params":{"session_id":sid,"context":"editor","key":"<C-x>g","action":"test.accept"}}),
            )
            .await;
            assert!(read_reply(&mut cr, 15).await["result"]["registration_id"].is_string());
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":16,"method":"ui.delete_keymap","params":{"session_id":sid,"context":"editor","key":"ctrl+x g"}}),
            )
            .await;
            let del_ok = read_reply(&mut cr, 16).await;
            assert_eq!(del_ok["result"]["key"], "ctrl+x g", "{del_ok}");
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":17,"method":"ui.delete_keymap","params":{"session_id":sid,"context":"editor","key":"ctrl+x g"}}),
            )
            .await;
            let del_miss = read_reply(&mut cr, 17).await;
            assert_eq!(del_miss["error"]["data"]["code"], "ui.unknown_keymap", "{del_miss}");

            // Editor sync: `ui.update_editor`, `set_editor { keep_draft = true, prepend = true }`, local path rejection, and `set_external_editor`.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":20,"method":"ui.update_editor","params":{"session_id":sid,"text":"hello draft","offset":5,"shell_mode":true,"image_markers":["[Image #1]"]}}),
            )
            .await;
            let ed = read_reply(&mut cr, 20).await;
            assert_eq!(ed["result"]["text"], "hello draft", "{ed}");
            assert_eq!(ed["result"]["offset"], 5, "{ed}");

            // Reject local filesystem path in `image_markers`.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":21,"method":"ui.update_editor","params":{"session_id":sid,"text":"x","image_markers":["/home/secret.png"]}}),
            )
            .await;
            assert_eq!(read_reply(&mut cr, 21).await["error"]["code"], -32602);

            // `keep_draft = true` keeps non-empty buffer; `prepend = true` prepends cleanly.
            rt.host.lua().load(r#"mare.ui.set_editor("ignored", { keep_draft = true })"#).exec().unwrap();
            assert!(!rt.host.shell.editor_is_empty());
            rt.host.lua().load(r#"mare.ui.set_editor("prefix", { prepend = true })"#).exec().unwrap();

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":22,"method":"ui.set_external_editor","params":{"session_id":sid,"action":"start"}})).await;
            let st = read_reply(&mut cr, 22).await;
            assert_eq!(st["result"]["running"], true, "{st}");
            assert_eq!(st["result"]["text"], "prefix\n\nhello draft", "{st}");

            // While external editor is active, `ui.update_editor` is rejected as `busy`.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":220,"method":"ui.update_editor","params":{"session_id":sid,"text":"locked"}})).await;
            let locked = read_reply(&mut cr, 220).await;
            assert_eq!(locked["error"]["data"]["code"], "busy", "{locked}");

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":23,"method":"ui.set_external_editor","params":{"session_id":sid,"action":"commit","text":"final text"}})).await;
            let cm = read_reply(&mut cr, 23).await;
            assert_eq!(cm["result"]["running"], false, "{cm}");
            assert_eq!(cm["result"]["text"], "final text", "{cm}");

            // `ui.send_editor` submits current draft and clears editor buffer.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":24,"method":"ui.send_editor","params":{"session_id":sid}})).await;
            let sub = read_reply(&mut cr, 24).await;
            assert!(sub.get("error").is_none(), "{sub}");
            assert!(rt.host.shell.editor_is_empty());

            // Detaching removes connection-owned runtime keymap handles (`<F6>` goes away).
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":25,"method":"ui.detach","params":{"session_id":sid}})).await;
            let det = read_reply(&mut cr, 25).await;
            assert_eq!(det["result"]["session_id"], sid, "{det}");
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":26,"method":"ui.call_keymap","params":{"session_id":sid,"context":"editor","key":"<F6>"}})).await;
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

#[tokio::test]
async fn in_place_new_takeover_cancels_pending_input() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr1, mut cw1, task1, old_sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&old_sid).unwrap();
            rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":10,"method":"ui.attach","params":{"session_id":old_sid,"responder":true}})).await;
            assert!(read_reply(&mut cr1, 10).await.get("error").is_none());
            let host = rt.host.clone();
            let old_input = tokio::task::spawn_local(async move {
                host.lua().load(r#"return mare.ui.input({ title = "Old session" })"#).eval_async::<mlua::Value>().await
            });
            loop {
                let msg = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr1)).await.unwrap();
                if msg["method"] == "ui.input" {
                    assert_eq!(msg["params"]["session_id"], old_sid);
                    break;
                }
            }
            let service = rt.host.service_table("session").unwrap();
            rt.host.lua().globals().set("TRANSITION_SVC", service).unwrap();
            let result = rt.host.lua().load(r#"
                return TRANSITION_SVC:transition({ mode = "new" }, { owner = TRANSITION_SVC:identity() })
            "#).call_async::<mlua::Table>(()).await.unwrap();
            assert_eq!(result.get::<String>("status").unwrap(), "applied");
            let new_sid = rpc.manager.active_ids().into_iter().find(|id| id != &old_sid).unwrap();
            let host = rt.host.clone();
            let input = tokio::task::spawn_local(async move {
                host.lua().load(r#"return mare.ui.input({ title = "New session" })"#).eval_async::<mlua::Value>().await
            });
            loop {
                let msg = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr1)).await.unwrap();
                if msg["method"] == "ui.input" {
                    assert_eq!(msg["params"]["session_id"], new_sid);
                    break;
                }
            }
            let (client2, server2) = tokio::io::duplex(131072);
            let (sr2, sw2) = tokio::io::split(server2);
            let task2 = tokio::task::spawn_local(serve_manager(rpc.clone(), sr2, sw2, true, None, std::future::pending()));
            let (cr2, mut cw2) = tokio::io::split(client2);
            let mut cr2 = BufReader::new(cr2);
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}})).await;
            assert!(read_reply(&mut cr2, 1).await.get("error").is_none());
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":new_sid,"responder":true}})).await;
            assert!(read_reply(&mut cr2, 2).await.get("error").is_none());
            let _ = tokio::time::timeout(Duration::from_secs(2), input).await.expect("old input must be cancelled").unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(2), old_input).await.expect("pre-transition input must not be orphaned").unwrap();
            drop((cw1, cr1, cw2, cr2));
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(5), task2).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        }).await;
}

#[tokio::test]
async fn ui_attach_responder_and_detach_does_not_leak_caps_ui_to_new_session() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, s1) = setup_rpc(false).await;
            let rt1 = rpc.manager.session(&s1).unwrap();
            assert!(rt1.host.answerer.holder().is_none(), "capabilities.ui = false must not auto-claim answerer");

            // Attach as responder to s1 only, verify s1 UI works, then detach.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":10,"method":"ui.attach","params":{"session_id":s1,"responder":true}}),
            )
            .await;
            let att = read_reply(&mut cr, 10).await;
            assert_eq!(att["result"]["responder"], json!(true), "{att}");
            assert!(rt1.host.answerer.holder().is_some());

            let h1 = rt1.host.clone();
            let confirm_task = tokio::task::spawn_local(async move {
                h1.lua().load(r#"return mare.ui.confirm("ok?")"#).eval_async::<Option<bool>>().await.unwrap()
            });
            let req = loop {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr)).await.unwrap();
                if m["method"] == "ui.confirm" {
                    break m;
                }
            };
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":req["id"],"result":{"confirmed":true}})).await;
            assert_eq!(confirm_task.await.unwrap(), Some(true));

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":11,"method":"ui.detach","params":{"session_id":s1}})).await;
            assert!(read_reply(&mut cr, 11).await.get("error").is_none());
            assert!(rt1.host.answerer.holder().is_none());

            // Creating a new session s2 on the same connection must NOT auto-bind it as UI answerer.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":12,"method":"session.create","params":{}})).await;
            let created = read_reply(&mut cr, 12).await;
            assert!(created.get("error").is_none(), "{created}");
            let s2 = created["result"]["session_id"].as_str().unwrap().to_string();
            let rt2 = rpc.manager.session(&s2).unwrap();
            assert!(
                rt2.host.answerer.holder().is_none(),
                "ui.attach on s1 must not mutate connection caps.ui and hijack s2 answerer"
            );

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn in_place_transition_editor_mirror_callbacks_use_live_session_id() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, old_sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&old_sid).unwrap();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":10,"method":"ui.attach","params":{"session_id":old_sid,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr, 10).await.get("error").is_none());

            let service = rt.host.service_table("session").unwrap();
            rt.host.lua().globals().set("TRANSITION_SVC_ED", service).unwrap();
            let result = rt
                .host
                .lua()
                .load(
                    r#"
                    return TRANSITION_SVC_ED:transition({ mode = "new" }, { owner = TRANSITION_SVC_ED:identity() })
                    "#,
                )
                .call_async::<mlua::Table>(())
                .await
                .unwrap();
            assert_eq!(result.get::<String>("status").unwrap(), "applied");
            let new_sid = rpc.manager.active_ids().into_iter().find(|id| id != &old_sid).unwrap();

            // Invoke the host's installed `frontend.update_editor` mirror callback after rekey.
            rt.host.lua().load(r#"assert(mare.ui.frontend.update_editor("after rekey", {}))"#).exec().unwrap();

            let mut got_sid = None;
            for _ in 0..12 {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr)).await.unwrap();
                if m["method"] == "ui.editor_state" && m["params"]["text"] == "after rekey" {
                    got_sid = m["params"]["session_id"].as_str().map(str::to_string);
                    break;
                }
            }
            assert_eq!(
                got_sid.as_deref(),
                Some(new_sid.as_str()),
                "update_editor mirror must emit live new session_id after in-place transition"
            );

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn ui_attach_responder_survives_reattach_and_unrelated_set_capabilities_and_respects_ui_withdrawal() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, s1) = setup_rpc(false).await;
            let rt1 = rpc.manager.session(&s1).unwrap();

            // 1. Attach as per-session responder on s1 while connection caps.ui == false.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":10,"method":"ui.attach","params":{"session_id":s1,"responder":true}}),
            )
            .await;
            let att = read_reply(&mut cr, 10).await;
            assert_eq!(att["result"]["responder"], json!(true), "{att}");

            // 2. Re-attaching on s1 to update viewport/takeover (omitting `responder`) must keep responder active.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":11,"method":"ui.attach","params":{"session_id":s1,"viewport":{"width":100,"height":30}}}),
            )
            .await;
            let reatt = read_reply(&mut cr, 11).await;
            assert_eq!(
                reatt["result"]["responder"],
                json!(true),
                "omitting responder on re-attach must preserve existing per-session responder: {reatt}"
            );

            let h1 = rt1.host.clone();
            let confirm_reatt = tokio::task::spawn_local(async move {
                h1.lua().load(r#"return mare.ui.confirm("after reattach")"#).eval_async::<Option<bool>>().await.unwrap()
            });
            let req = loop {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr)).await.unwrap();
                if m["method"] == "ui.confirm" {
                    break m;
                }
            };
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":req["id"],"result":{"confirmed":true}})).await;
            assert_eq!(confirm_reatt.await.unwrap(), Some(true));

            // 3. Updating unrelated connection capabilities (keeping caps.ui == false) must not evict s1's
            //    per-session responder lease, nor leak caps.ui to newly created s2.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":12,"method":"connection.set_capabilities","params":{"capabilities":{"callbacks":true,"ui":false,"approvals":false,"elicitation":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 12).await.get("error").is_none());

            let h1 = rt1.host.clone();
            let confirm_caps = tokio::task::spawn_local(async move {
                h1.lua()
                    .load(r#"return mare.ui.confirm("after set_capabilities")"#)
                    .eval_async::<Option<bool>>()
                    .await
                    .unwrap()
            });
            let req = loop {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr)).await.unwrap();
                if m["method"] == "ui.confirm" {
                    break m;
                }
            };
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":req["id"],"result":{"confirmed":true}})).await;
            assert_eq!(confirm_caps.await.unwrap(), Some(true));

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":13,"method":"session.create","params":{}})).await;
            let created = read_reply(&mut cr, 13).await;
            let s2 = created["result"]["session_id"].as_str().unwrap().to_string();
            let rt2 = rpc.manager.session(&s2).unwrap();
            assert!(rt2.host.answerer.holder().is_none(), "s2 must remain unaffected while caps.ui == false");

            // 4. Explicitly enabling then withdrawing connection-level `ui` MUST withdraw s1's responder too.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":14,"method":"connection.set_capabilities","params":{"capabilities":{"callbacks":true,"ui":true,"approvals":false,"elicitation":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 14).await.get("error").is_none());
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":15,"method":"connection.set_capabilities","params":{"capabilities":{"callbacks":true,"ui":false,"approvals":false,"elicitation":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 15).await.get("error").is_none());
            assert!(rt1.host.answerer.holder().is_none(), "explicit ui withdrawal must release s1 answerer");
            assert!(rt2.host.answerer.holder().is_none(), "explicit ui withdrawal must release s2 answerer");

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn withdrawing_ui_responder_and_disconnect_clear_responder_and_release_answerer() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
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

            let (rem_client, rem_server) = tokio::io::duplex(131072);
            let (rsr, rsw) = tokio::io::split(rem_server);
            let rem_task = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                rsr,
                rsw,
                Principal::Owner,
                false,
                None,
                std::future::pending(),
            ));
            let (rcr, mut rcw) = tokio::io::split(rem_client);
            let mut rcr = BufReader::new(rcr);

            rpc_send(
                &mut rcw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocol_version": mare_protocol::PROTOCOL_VERSION,
                        "capabilities": { "callbacks": true, "ui": false }
                    }
                }),
            )
            .await;
            assert!(read_reply(&mut rcr, 1).await.get("error").is_none());

            // 1. Acquire per-session UI responder, then re-attach with `responder: false`.
            rpc_send(
                &mut rcw,
                json!({"jsonrpc":"2.0","id":10,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert_eq!(read_reply(&mut rcr, 10).await["result"]["responder"], json!(true));
            let holder = rt.host.answerer.holder().expect("owner must hold answerer");
            assert!(rt.host.shell.is_responder(holder));

            rpc_send(
                &mut rcw,
                json!({"jsonrpc":"2.0","id":11,"method":"ui.attach","params":{"session_id":sid,"responder":false,"viewport":{"width":90,"height":30}}}),
            )
            .await;
            let reatt = read_reply(&mut rcr, 11).await;
            assert!(reatt.get("error").is_none(), "{reatt}");
            assert_eq!(reatt["result"]["responder"], json!(false), "{reatt}");
            assert!(!rt.host.shell.is_responder(holder), "re-attach with responder=false must clear responder");
            assert!(
                rt.host.answerer.holder().is_none(),
                "re-attach dropping responder from true to false must release host.answerer"
            );

            // 2. Enable `ui: true` + acquire responder, then withdraw `ui` via `connection.set_capabilities`.
            rpc_send(
                &mut rcw,
                json!({"jsonrpc":"2.0","id":12,"method":"connection.set_capabilities","params":{"capabilities":{"callbacks":true,"ui":true,"approvals":false,"elicitation":false}}}),
            )
            .await;
            assert!(read_reply(&mut rcr, 12).await.get("error").is_none());
            rpc_send(
                &mut rcw,
                json!({"jsonrpc":"2.0","id":13,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert_eq!(read_reply(&mut rcr, 13).await["result"]["responder"], json!(true));
            assert_eq!(rt.host.answerer.holder(), Some(holder));
            assert!(rt.host.shell.is_responder(holder));

            rpc_send(
                &mut rcw,
                json!({"jsonrpc":"2.0","id":14,"method":"connection.set_capabilities","params":{"capabilities":{"callbacks":true,"ui":false,"approvals":false,"elicitation":false}}}),
            )
            .await;
            assert!(read_reply(&mut rcr, 14).await.get("error").is_none());
            assert!(
                !rt.host.shell.is_responder(holder),
                "withdrawing ui capability during set_capabilities must clear per-session responder"
            );
            assert!(
                rt.host.answerer.holder().is_none(),
                "withdrawing ui capability during set_capabilities must release host.answerer"
            );

            // 3. Re-acquire responder and disconnect: responder and answerer must both be cleared.
            rpc_send(
                &mut rcw,
                json!({"jsonrpc":"2.0","id":15,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert_eq!(read_reply(&mut rcr, 15).await["result"]["responder"], json!(true));
            assert_eq!(rt.host.answerer.holder(), Some(holder));
            assert!(rt.host.shell.is_responder(holder));

            drop((rcw, rcr));
            tokio::time::timeout(Duration::from_secs(5), rem_task).await.unwrap().unwrap();
            assert!(!rt.host.shell.is_responder(holder), "disconnect must clear responder");
            assert!(!rt.host.shell.is_attached(holder), "disconnect must detach shell");
            assert!(rt.host.answerer.holder().is_none(), "disconnect must release host.answerer");

            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn on_revoke_and_ui_detach_isolated_by_session_id() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr1, mut cw1, task1, s1) = setup_rpc(true).await;
            let mut opts2 = rpc.clone_base_opts(None).unwrap();
            opts2.args = json!({ "no_session": true });
            let rt2 = rpc.manager.create_session(opts2).await.unwrap();
            let s2 = rt2.session_id.clone();

            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":10,"method":"ui.attach","params":{"session_id":s1,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 10).await.get("error").is_none());
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":11,"method":"ui.attach","params":{"session_id":s2,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 11).await.get("error").is_none());

            // Start a pending `mare.ui.input` on S2.
            let rt2_c = rt2.clone();
            let input_task = tokio::task::spawn_local(async move {
                rt2_c
                    .host
                    .lua()
                    .load(r#"return mare.ui.input({ title = "Need S2 input", placeholder = "init" })"#)
                    .eval_async::<mlua::Value>()
                    .await
            });
            let cb_req = loop {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr1)).await.unwrap();
                if m["method"] == "ui.input" {
                    break m;
                }
            };
            let cb_id = cb_req["id"].clone();
            assert_eq!(cb_req["params"]["session_id"], s2, "Must carry session_id: {cb_req}");

            // Detaching UI from S1 must NOT cancel S2 pending ui.input or wipe conn1 caps.
            rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":12,"method":"ui.detach","params":{"session_id":s1}})).await;
            assert!(read_reply(&mut cr1, 12).await.get("error").is_none());
            tokio::task::yield_now().await;
            assert!(!input_task.is_finished(), "ui.detach on S1 must not cancel S2 pending ui.input");

            // Reply to S2 ui.input and confirm it completes normally.
            rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":cb_id,"result":{"text":"s2 answer"}})).await;
            let val = tokio::time::timeout(Duration::from_secs(2), input_task).await.unwrap().unwrap().unwrap();
            assert_eq!(val.as_string().map(|s| s.to_string_lossy()).as_deref(), Some("s2 answer"));

            drop(cw1);
            drop(cr1);
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn peer_cannot_bypass_primary_via_ui_or_keymap() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } },
                    "peer": { "allow": ["ui.get_keymap", "ui.invalidate", "ui.*", "keymap.*"] }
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

            let (p_cli, p_srv) = tokio::io::duplex(65536);
            let (psr, psw) = tokio::io::split(p_srv);
            let ptask = tokio::task::spawn_local(serve_manager(
                rpc.clone(),
                psr,
                psw,
                false,
                Some(999),
                std::future::pending(),
            ));
            let (pcr, mut pcw) = tokio::io::split(p_cli);
            let mut pcr = BufReader::new(pcr);

            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version": "3.0", "capabilities":{}}}))
                .await;
            assert!(read_reply(&mut pcr, 1).await.get("error").is_none());

            for (id, method, params, expected_code, expected_err) in [
                (2, "ui.attach", json!({"session_id": sid, "responder": false, "takeover": ["editor"]}), -32601, None),
                (3, "ui.update_editor", json!({"session_id": sid, "text": "pwned"}), -32000, Some("denied")),
                (4, "ui.send_editor", json!({"session_id": sid, "text": "pwned prompt"}), -32000, Some("denied")),
                (5, "ui.call_keymap", json!({"session_id": sid, "action": "interrupt"}), -32000, Some("denied")),
                (6, "ui.set_external_editor", json!({"session_id": sid, "action": "start"}), -32000, Some("denied")),
                (
                    7,
                    "ui.set_keymap",
                    json!({"session_id": sid, "context": "editor", "key": "<F7>", "action": "redraw"}),
                    -32000,
                    Some("denied"),
                ),
                (
                    8,
                    "ui.delete_keymap",
                    json!({"session_id": sid, "context": "editor", "key": "<F7>"}),
                    -32000,
                    Some("denied"),
                ),
                (9, "ui.invalidate", json!({"session_id": sid, "component": "status"}), -32000, Some("denied")),
            ] {
                rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).await;
                let reply = read_reply(&mut pcr, id).await;
                assert_eq!(reply["error"]["code"], expected_code, "peer must be rejected for `{method}`: {reply}");
                if let Some(code_str) = expected_err {
                    assert_eq!(reply["error"]["data"]["code"], code_str, "{reply}");
                }
            }
            // Read-only `ui.get_keymap` IS permitted for peer when granted by exact name (while wildcards and primary methods stay denied).
            rpc_send(&mut pcw, json!({"jsonrpc":"2.0","id":10,"method":"ui.get_keymap","params":{"session_id":sid}}))
                .await;
            let snap_rep = read_reply(&mut pcr, 10).await;
            assert!(snap_rep.get("error").is_none(), "{snap_rep}");

            drop(pcw);
            drop(pcr);
            tokio::time::timeout(Duration::from_secs(5), ptask).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
            drop(host_guard);
        })
        .await;
}

#[tokio::test]
async fn editor_submit_validates_before_clearing_draft_and_preserves_attachments() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&sid).unwrap();
            rt.host
                .shell
                .update_editor_input(
                    Some(&sid),
                    "keep this draft".into(),
                    Some(4),
                    None,
                    Some(vec!["[Image #1]".into()]),
                    None,
                )
                .unwrap();

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":10,"method":"ui.send_editor","params":{"session_id":sid,"text":"   "}}),
            )
            .await;
            let err = read_reply(&mut cr, 10).await;
            assert_eq!(err["error"]["code"], -32602, "{err}");
            assert!(!rt.host.shell.editor_is_empty(), "draft must survive failed validation!");

            // Metadata-only shell.editor_attachments with empty text and no `attachments` payload MUST refuse
            // `invalid_arguments` and preserve the shell draft and attachment metadata.
            rt.host
                .shell
                .update_editor_input(
                    Some(&sid),
                    "".into(),
                    None,
                    None,
                    None,
                    Some(vec![mare_protocol::UiEditorAttachment {
                        attachment_id: "att-1".into(),
                        label: Some("[Image #1]".into()),
                        mime_type: Some("image/png".into()),
                        width: Some(10),
                        height: Some(10),
                    }]),
                )
                .unwrap();
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":11,"method":"ui.send_editor","params":{"session_id":sid}}))
                .await;
            let meta_only_err = read_reply(&mut cr, 11).await;
            assert_eq!(
                meta_only_err["error"]["code"], -32602,
                "metadata-only empty submission must refuse invalid_arguments: {meta_only_err}"
            );
            assert_eq!(meta_only_err["error"]["data"]["code"], "invalid_arguments", "{meta_only_err}");
            assert_eq!(rt.host.shell.peek_editor().1.len(), 1, "metadata attachments must survive refused submit");

            // Submitting `ui.send_editor` with real `{ data, mime }` attachment payload routes via `build_input_opts`
            // into the agent message history / events and clears the shell attachment metadata on success.
            let png_b64 =
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 12,
                    "method": "ui.send_editor",
                    "params": {
                        "session_id": sid,
                        "attachments": [{ "kind": "image", "mime": "image/png", "data": png_b64 }]
                    }
                }),
            )
            .await;
            let mut saw_image_event = false;
            let ok_att = loop {
                let msg = rpc_read(&mut cr).await;
                if msg["id"] == 12 {
                    break msg;
                }
                if msg["method"] == "event" && msg.to_string().contains(png_b64) {
                    saw_image_event = true;
                }
            };
            assert!(ok_att.get("error").is_none(), "real attachment submission failed: {ok_att}");
            if let Some(turn_id) = ok_att["result"]["result"]["turn_id"].as_str() {
                let _ = call_service(&rt.host, "agent", "wait", vec![json!(turn_id)]).await.unwrap();
            }
            assert!(rt.host.shell.peek_editor().1.is_empty(), "submitted shell attachment metadata must be cleared");
            let msgs = call_service(&rt.host, "agent", "messages", vec![]).await.unwrap();
            let msgs_str = serde_json::to_string(&msgs).unwrap();
            assert!(
                msgs_str.contains(png_b64) && msgs_str.contains("image/png"),
                "agent messages must contain submitted image block via build_input_opts: {msgs}"
            );
            // `events.subscribe` forwards on its own cursor task, so the event carrying `png_b64`
            // may arrive after the `ui.send_editor` reply (id=12). Keep reading with an upper bound.
            if !saw_image_event {
                let deadline = crate::testkit::scaled_test_timeout(Duration::from_secs(5));
                saw_image_event = tokio::time::timeout(deadline, async {
                    loop {
                        let msg = rpc_read(&mut cr).await;
                        if msg["method"] == "event" && msg.to_string().contains(png_b64) {
                            return true;
                        }
                    }
                })
                .await
                .unwrap_or(false);
            }
            assert!(saw_image_event, "submitted image payload must reach emitted session events");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[test]
fn denied_uses_registered_code_not_internal() {
    let err = ui_bridge::denied_for_test("nope");
    let wire = serde_json::to_value(err.normalized()).unwrap();
    assert_eq!(wire["code"], -32000, "{wire}");
    assert_eq!(wire["data"]["code"], "denied", "{wire}");
}

#[tokio::test]
async fn responder_false_takeover_receives_updates_without_double_delivery() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, _cr1, _cw1, task1, sid) = setup_rpc(false).await;
            let rt = rpc.manager.session(&sid).unwrap();
            let (c2, s2) = tokio::io::duplex(65536);
            let (sr2, sw2) = tokio::io::split(s2);
            let task2 = tokio::task::spawn_local(serve_manager(rpc.clone(), sr2, sw2, true, None, std::future::pending()));
            let (cr2, mut cw2) = tokio::io::split(c2);
            let mut cr2 = BufReader::new(cr2);
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version": "3.0", "capabilities":{"ui":false}}})).await;
            assert!(read_reply(&mut cr2, 1).await.get("error").is_none());

            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":false,"takeover":["working","widget:*"]}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 2).await.get("error").is_none());

            rt.host.lua().load(r#"mare.ui.set_widget("w2", "above-editor", mare.ui.Line("hello"), 1)"#).exec().unwrap();
            let mut updates = 0;
            let mut ui_widgets = 0;
            while let Ok(msg) = tokio::time::timeout(Duration::from_millis(300), rpc_read(&mut cr2)).await {
                if msg["method"] == "ui/component-updated" && msg["params"]["component"] == "widget:w2" {
                    updates += 1;
                } else if msg["method"] == "ui.widget" {
                    ui_widgets += 1;
                }
            }
            assert_eq!(updates, 1, "responder=false takeover must receive ui/component-updated once");
            assert_eq!(ui_widgets, 0, "responder=false takeover must not receive ui.widget");

            drop(cw2);
            drop(cr2);
            drop(_cw1);
            drop(_cr1);
            tokio::time::timeout(Duration::from_secs(5), task2).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn ui_detach_preserves_approvals_and_session_close_cancels_ui_and_external_editor_blocks_callback() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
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
            let rt1 = manager.create_session(opts.clone()).await.unwrap();
            let s1 = rt1.session_id.clone();
            let mut opts2 = opts.clone();
            opts2.args = json!({ "no_session": true });
            let rt2 = manager.create_session(opts2).await.unwrap();
            let s2 = rt2.session_id.clone();
            let rpc = RpcRuntime::new(manager, opts, rt1.host.clone(), Some(s1.clone()), false);

            let (client, server) = tokio::io::duplex(131072);
            let (sr, sw) = tokio::io::split(server);
            let task = tokio::task::spawn_local(serve_manager(rpc.clone(), sr, sw, true, None, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version": "3.0", "capabilities":{"ui":true,"approvals":true}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 1).await.get("error").is_none());

            // Attach UI on S1 with approvals enabled, start external editor, verify callback ui.editor is busy.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":s1,"responder":true}})).await;
            assert!(read_reply(&mut cr, 2).await.get("error").is_none());
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":3,"method":"ui.set_external_editor","params":{"session_id":s1,"action":"start"}})).await;
            assert_eq!(read_reply(&mut cr, 3).await["result"]["running"], true);
            let (_, ed_err): (mlua::Value, Option<String>) = rt1
                .host
                .lua()
                .load(r#"return mare.ui.editor({ title = "cb" })"#)
                .eval_async()
                .await
                .unwrap();
            assert!(ed_err.as_deref().is_some_and(|e| e.contains("active")), "external editor must block callback editor: {ed_err:?}");
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":4,"method":"ui.set_external_editor","params":{"session_id":s1,"action":"cancel"}})).await;
            assert_eq!(read_reply(&mut cr, 4).await["result"]["running"], false);

            // Detaching UI from S1 keeps AnswererSlot for approvals on S1.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":5,"method":"ui.detach","params":{"session_id":s1}})).await;
            assert!(read_reply(&mut cr, 5).await.get("error").is_none());
            assert!(rt1.host.answerer.holder().is_some(), "approvals capability must keep answerer slot on S1");
            assert!(!rt1.host.answerer.has_saved_ui(rt1.host.answerer.holder().unwrap()));

            // Closing S2 via session.close cancels pending ui.input on S2.
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":6,"method":"ui.attach","params":{"session_id":s2,"responder":true}})).await;
            assert!(read_reply(&mut cr, 6).await.get("error").is_none());
            let rt2_c = rt2.clone();
            let inp = tokio::task::spawn_local(async move {
                rt2_c
                    .host
                    .lua()
                    .load(r#"return mare.ui.input({ title = "S2 Close Test" })"#)
                    .eval_async::<(mlua::Value, Option<String>)>()
                    .await
            });
            loop {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr)).await.unwrap();
                if m["method"] == "ui.input" {
                    assert_eq!(m["params"]["session_id"], s2);
                    break;
                }
            }
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":7,"method":"session.close","params":{"session_id":s2}})).await;
            assert!(read_reply(&mut cr, 7).await.get("error").is_none());
            let (_v, reason) = tokio::time::timeout(Duration::from_secs(2), inp).await.unwrap().unwrap().unwrap();
            assert_eq!(reason.as_deref(), Some("unavailable"), "session.close must cancel pending ui.input cleanly");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
            drop(host_guard);
        })
        .await;
}

#[tokio::test]
async fn legacy_unknown_fields_are_rejected_without_default_session_fallback() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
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
            let rt1 = manager.create_session(opts.clone()).await.unwrap();
            let s1 = rt1.session_id.clone();
            let mut opts2 = opts.clone();
            opts2.args = json!({ "no_session": true });
            let rt2 = manager.create_session(opts2).await.unwrap();
            let s2 = rt2.session_id.clone();
            let rpc = RpcRuntime::new(manager, opts, rt1.host.clone(), Some(s1.clone()), false);

            let (client, server) = tokio::io::duplex(131072);
            let (sr, sw) = tokio::io::split(server);
            let task = tokio::task::spawn_local(serve_manager(rpc.clone(), sr, sw, true, None, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version": "3.0", "capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr, 1).await.get("error").is_none());

            // 1) Legacy `sessionId` or unknown camelCase fields must NEVER silently attach/subscribe/mutate S1 (default session).
            for (idx, (method, params)) in [
                ("ui.attach", json!({ "sessionId": s2, "responder": true })),
                ("ui.attach", json!({ "session_id": s2, "responder": true, "legacyTakeover": true })),
                ("ui.get_select_preview", json!({ "sessionId": s2, "selectId": "sel-1", "index": 0 })),
                ("events.subscribe", json!({ "sessionId": s2 })),
                ("agent.get", json!({ "sessionId": s2 })),
                ("ui.update_editor", json!({ "sessionId": s2, "text": "legacy-leak" })),
                ("ui.set_external_editor", json!({ "sessionId": s2, "action": "start" })),
            ]
            .into_iter()
            .enumerate()
            {
                let id = 10 + idx as i64;
                rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await;
                let reply = read_reply(&mut cr, id).await;
                assert_eq!(
                    reply["error"]["code"], -32602,
                    "{method} with legacy/unknown fields must fail with -32602 instead of falling back: {reply}"
                );
            }
            assert!(rt1.host.answerer.holder().is_none(), "rejected ui.attach must not attach default session S1");
            assert!(rt2.host.answerer.holder().is_none(), "rejected ui.attach must not attach S2");
            assert_eq!(rt1.host.shell.peek_editor().0, "", "rejected ui.update_editor must not mutate S1 editor");
            assert!(
                !rt1.host.shell.is_external_editor_running(),
                "rejected ui.set_external_editor must not start S1 external editor"
            );

            // 2) Attach both sessions using canonical `session_id`, then ensure `ui.detach` with legacy `sessionId`
            // rejects cleanly and does NOT silently detach default session S1 or S2.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":30,"method":"ui.attach","params":{"session_id":s1,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr, 30).await.get("error").is_none());
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":31,"method":"ui.attach","params":{"session_id":s2,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr, 31).await.get("error").is_none());

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":32,"method":"ui.detach","params":{"sessionId":s2}})).await;
            let detach_err = read_reply(&mut cr, 32).await;
            assert_eq!(detach_err["error"]["code"], -32602, "ui.detach with legacy sessionId must fail: {detach_err}");
            assert!(rt1.host.answerer.holder().is_some(), "rejected ui.detach must not detach default session S1");
            assert!(rt2.host.answerer.holder().is_some(), "rejected ui.detach must not detach S2");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
            drop(host_guard);
        })
        .await;
}

#[tokio::test]
async fn ui_set_keymap_contract_supports_priority_and_rejects_non_number_priority() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&sid).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    mare.keymap.action("p.low", function() end, { contexts = { "editor" }, desc = "low" })
                    mare.keymap.action("p.high", function() end, { contexts = { "editor" }, desc = "high" })
                    "#,
                )
                .exec()
                .unwrap();

            // Connect a second client so distinct connections (distinct owners) register competing priorities.
            let (client2, server2) = tokio::io::duplex(131072);
            let (sr2, sw2) = tokio::io::split(server2);
            let task2 = tokio::task::spawn_local(serve_manager(rpc.clone(), sr2, sw2, true, None, std::future::pending()));
            let (cr2, mut cw2) = tokio::io::split(client2);
            let mut cr2 = BufReader::new(cr2);
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version": "3.0", "capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 1).await.get("error").is_none());

            // Reverse order check (high=20 registered BEFORE low=5 by a distinct owner): high still wins!
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":10,"method":"ui.set_keymap","params":{"session_id":sid,"context":"editor","key":"<F7>","action":"p.high","priority":20}}),
            )
            .await;
            assert!(read_reply(&mut cr, 10).await["result"]["registration_id"].is_string());

            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":11,"method":"ui.set_keymap","params":{"session_id":sid,"context":"editor","key":"<F7>","action":"p.low","priority":5}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 11).await["result"]["registration_id"].is_string());

            // Also verify forward order on `<F8>` (low=5 first, then high=20 from distinct owner).
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":12,"method":"ui.set_keymap","params":{"session_id":sid,"context":"editor","key":"<F8>","action":"p.low","priority":5}}),
            )
            .await;
            assert!(read_reply(&mut cr, 12).await["result"]["registration_id"].is_string());
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":13,"method":"ui.set_keymap","params":{"session_id":sid,"context":"editor","key":"<F8>","action":"p.high","priority":20}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 13).await["result"]["registration_id"].is_string());

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":14,"method":"ui.set_keymap","params":{"session_id":sid,"context":"editor","key":"<F7>","action":"p.low","priority":false}}),
            )
            .await;
            assert_eq!(read_reply(&mut cr, 14).await["error"]["code"], -32602);

            let (f7_winner, f8_winner, stored_prios): (String, String, Vec<i64>) = rt
                .host
                .lua()
                .load(
                    r#"
                    local f7, f8 = "", ""
                    local prios = {}
                    for _, b in ipairs(mare.keymap.list()) do
                        if b.key == "f7" and b.context == "editor" and f7 == "" then f7 = b.action end
                        if b.key == "f8" and b.context == "editor" and f8 == "" then f8 = b.action end
                        if b.key == "f7" and b.context == "editor" then prios[#prios + 1] = b.priority end
                    end
                    return f7, f8, prios
                    "#,
                )
                .eval()
                .unwrap();
            assert_eq!(f7_winner, "p.high");
            assert_eq!(f8_winner, "p.high");
            assert_eq!(stored_prios, vec![20, 5]);
            drop(cw2);
            drop(cr2);
            tokio::time::timeout(Duration::from_secs(5), task2).await.unwrap().unwrap();
            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn in_place_transition_updates_editor_mirror_session_id() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr1, mut cw1, task1, old_sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&old_sid).unwrap();
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":10,"method":"ui.attach","params":{"session_id":old_sid,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 10).await.get("error").is_none());

            let service = rt.host.service_table("session").unwrap();
            rt.host.lua().globals().set("TRANSITION_SVC", service).unwrap();
            let result = rt
                .host
                .lua()
                .load(
                    r#"
                    return TRANSITION_SVC:transition({ mode = "new" }, { owner = TRANSITION_SVC:identity() })
                    "#,
                )
                .call_async::<mlua::Table>(())
                .await
                .unwrap();
            assert_eq!(result.get::<String>("status").unwrap(), "applied");
            let new_sid = rpc.manager.active_ids().into_iter().find(|id| id != &old_sid).unwrap();

            // Calling `mare.ui.frontend.update_editor` after in-place transition must tag
            // emitted `ui.editor_state` notifications with `new_sid`.
            rt.host
                .lua()
                .load(r#"assert(mare.ui.frontend.update_editor("after-transition", {}) ~= nil)"#)
                .exec()
                .unwrap();
            let editor_sid = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let msg = rpc_read(&mut cr1).await;
                    if msg["method"] == "ui.editor_state"
                        && msg.pointer("/params/text").and_then(J::as_str) == Some("after-transition")
                    {
                        return msg["params"]["session_id"].as_str().unwrap_or_default().to_string();
                    }
                }
            })
            .await
            .expect("timed out waiting for ui.editor_state notification");
            assert_eq!(editor_sid, new_sid, "update_editor must emit new session_id after in-place transition");

            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn disconnect_releases_external_editor_lock_before_inflight_grace() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, _cr0, _cw0, task0, sid) = setup_rpc(false).await;
            let rt = rpc.manager.session(&sid).unwrap();
            // Register an async keymap action that deterministically holds an in-flight RPC task
            // open until `release_tx` fires, keeping `conn1` inside `wait_conn_inflight`.
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let entered_tx = std::rc::Rc::new(std::cell::RefCell::new(Some(entered_tx)));
            let release_rx = std::rc::Rc::new(std::cell::RefCell::new(Some(release_rx)));
            let hold_fn = mare_shared::lua::reg::test_async_fn(rt.host.lua(), move |_, _ev: mlua::Value| {
                    let entered_tx = entered_tx.clone();
                    let release_rx = release_rx.clone();
                    async move {
                        if let Some(tx) = entered_tx.borrow_mut().take() {
                            let _ = tx.send(());
                        }
                        let rx = release_rx.borrow_mut().take();
                        if let Some(rx) = rx {
                            let _ = rx.await;
                        }
                        Ok(true)
                    }
                })
                .unwrap();
            rt.host
                .lua()
                .load("local f = ...; mare.on('ui/resize', f)")
                .call::<()>(hold_fn)
                .unwrap();

            // Connect conn1 as a non-lifecycle owner (like a WebSocket frontend).
            let (client1, server1) = tokio::io::duplex(131072);
            let (sr1, sw1) = tokio::io::split(server1);
            let task1 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr1,
                sw1,
                Principal::Owner,
                false,
                None,
                std::future::pending(),
            ));
            let (cr1, mut cw1) = tokio::io::split(client1);
            let mut cr1 = BufReader::new(cr1);
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 1).await.get("error").is_none());

            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":10,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 10).await.get("error").is_none());

            // Acquire external editor lock on conn1.
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":11,"method":"ui.set_external_editor","params":{"session_id":sid,"action":"start"}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 11).await.get("error").is_none());

            // Trigger an inflight `ui.attach` viewport resize that stays parked in `ui/resize`
            // until `release_tx` fires, keeping `conn1` inside `wait_conn_inflight` after EOF.
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":12,"method":"ui.attach","params":{"session_id":sid,"responder":true,"viewport":{"width":123,"height":45}}}),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(2), entered_rx)
                .await
                .expect("ui/resize handler did not start")
                .unwrap();
            drop((cw1, cr1));
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            assert!(!task1.is_finished(), "conn1 must still be waiting in wait_conn_inflight");

            // Connect conn2 immediately while conn1 is still parked in `wait_conn_inflight`.
            let (client2, server2) = tokio::io::duplex(131072);
            let (sr2, sw2) = tokio::io::split(server2);
            let task2 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr2,
                sw2,
                Principal::Owner,
                false,
                None,
                std::future::pending(),
            ));
            let (cr2, mut cw2) = tokio::io::split(client2);
            let mut cr2 = BufReader::new(cr2);
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 1).await.get("error").is_none());
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 2).await.get("error").is_none());

            let started = std::time::Instant::now();
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":3,"method":"ui.update_editor","params":{"session_id":sid,"text":"reconnected"}}),
            )
            .await;
            let reply = tokio::time::timeout(Duration::from_millis(800), read_reply(&mut cr2, 3))
                .await
                .expect("update_editor reply timed out");
            let _ = release_tx.send(());
            assert!(
                reply.get("error").is_none(),
                "external editor lock must release immediately on conn1 disconnect (elapsed {:?}): {reply}",
                started.elapsed()
            );

            drop((cw2, cr2));
            drop((_cw0, _cr0));
            tokio::time::timeout(Duration::from_secs(5), task2).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(5), task0).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn multi_client_viewport_restores_remaining_client_on_detach() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr1, mut cw1, task1, sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&sid).unwrap();

            // Client 1 attaches with desktop viewport 120x40.
            rpc_send(
                &mut cw1,
                json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "ui.attach",
                    "params": {
                        "session_id": sid,
                        "responder": true,
                        "viewport": { "width": 120, "height": 40 }
                    }
                }),
            )
            .await;
            assert!(read_reply(&mut cr1, 10).await.get("error").is_none());
            assert_eq!(rt.host.ui.width.load(std::sync::atomic::Ordering::Relaxed), 120);
            assert_eq!(rt.host.ui.height.load(std::sync::atomic::Ordering::Relaxed), 40);

            // Client 2 attaches with narrow viewport 45x20.
            let (c2, s2) = tokio::io::duplex(65536);
            let (sr2, sw2) = tokio::io::split(s2);
            let task2 = tokio::task::spawn_local(serve_manager(rpc.clone(), sr2, sw2, true, None, std::future::pending()));
            let (cr2, mut cw2) = tokio::io::split(c2);
            let mut cr2 = BufReader::new(cr2);
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 1).await.get("error").is_none());
            rpc_send(
                &mut cw2,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "ui.attach",
                    "params": {
                        "session_id": sid,
                        "responder": false,
                        "viewport": { "width": 45, "height": 20 }
                    }
                }),
            )
            .await;
            assert!(read_reply(&mut cr2, 2).await.get("error").is_none());
            assert_eq!(rt.host.ui.width.load(std::sync::atomic::Ordering::Relaxed), 45);
            assert_eq!(rt.host.ui.height.load(std::sync::atomic::Ordering::Relaxed), 20);

            // Track ui/resize emissions on detach of Client 2.
            rt.host
                .lua()
                .load(
                    r#"
                    _G.__resize_count = 0
                    mare.on("ui/resize", function()
                        _G.__resize_count = _G.__resize_count + 1
                    end)
                    "#,
                )
                .exec()
                .unwrap();

            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":3,"method":"ui.detach","params":{"session_id":sid}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 3).await.get("error").is_none());

            assert_eq!(
                rt.host.ui.width.load(std::sync::atomic::Ordering::Relaxed),
                120,
                "detaching narrow client must restore remaining attached client's width"
            );
            assert_eq!(
                rt.host.ui.height.load(std::sync::atomic::Ordering::Relaxed),
                40,
                "detaching narrow client must restore remaining attached client's height"
            );
            let resizes: i64 = rt.host.lua().load("return _G.__resize_count").eval().unwrap();
            assert!(resizes >= 1, "restoring viewport on detach must emit ui/resize");

            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(5), task2).await.unwrap().unwrap();
            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

/// Regression for #1040: `ui.invalidate` viewport updates must be recorded in `UiShellState`
/// so detaching another client restores the resized viewport rather than the stale attach-time size.
#[tokio::test]
async fn ui_invalidate_viewport_update_is_restored_after_other_client_detaches() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr1, mut cw1, task1, sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&sid).unwrap();

            // Client A attaches with viewport 80x24.
            rpc_send(
                &mut cw1,
                json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "ui.attach",
                    "params": {
                        "session_id": sid,
                        "responder": true,
                        "viewport": { "width": 80, "height": 24 }
                    }
                }),
            )
            .await;
            assert!(read_reply(&mut cr1, 10).await.get("error").is_none());
            assert_eq!(rt.host.ui.width.load(std::sync::atomic::Ordering::Relaxed), 80);
            assert_eq!(rt.host.ui.height.load(std::sync::atomic::Ordering::Relaxed), 24);

            // Client A resizes via ui.invalidate to 120x40.
            rpc_send(
                &mut cw1,
                json!({
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "ui.invalidate",
                    "params": {
                        "session_id": sid,
                        "viewport": { "width": 120, "height": 40 }
                    }
                }),
            )
            .await;
            assert!(read_reply(&mut cr1, 11).await.get("error").is_none());
            assert_eq!(rt.host.ui.width.load(std::sync::atomic::Ordering::Relaxed), 120);
            assert_eq!(rt.host.ui.height.load(std::sync::atomic::Ordering::Relaxed), 40);

            // Client B attaches with viewport 100x30.
            let (c2, s2) = tokio::io::duplex(65536);
            let (sr2, sw2) = tokio::io::split(s2);
            let task2 = tokio::task::spawn_local(serve_manager(rpc.clone(), sr2, sw2, true, None, std::future::pending()));
            let (cr2, mut cw2) = tokio::io::split(c2);
            let mut cr2 = BufReader::new(cr2);
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 1).await.get("error").is_none());
            rpc_send(
                &mut cw2,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "ui.attach",
                    "params": {
                        "session_id": sid,
                        "responder": false,
                        "viewport": { "width": 100, "height": 30 }
                    }
                }),
            )
            .await;
            assert!(read_reply(&mut cr2, 2).await.get("error").is_none());
            assert_eq!(rt.host.ui.width.load(std::sync::atomic::Ordering::Relaxed), 100);
            assert_eq!(rt.host.ui.height.load(std::sync::atomic::Ordering::Relaxed), 30);

            // Client B detaches -> must restore Client A's resized viewport (120x40), not stale (80x24).
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":3,"method":"ui.detach","params":{"session_id":sid}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 3).await.get("error").is_none());
            assert_eq!(
                rt.host.ui.width.load(std::sync::atomic::Ordering::Relaxed),
                120,
                "detaching client B must restore client A's invalidated width (120), not attach-time 80"
            );
            assert_eq!(
                rt.host.ui.height.load(std::sync::atomic::Ordering::Relaxed),
                40,
                "detaching client B must restore client A's invalidated height (40), not attach-time 24"
            );

            // Partial ui.invalidate (width-only) preserves Client A's height (40) across B re-attach/detach.
            rpc_send(
                &mut cw1,
                json!({
                    "jsonrpc": "2.0",
                    "id": 12,
                    "method": "ui.invalidate",
                    "params": {
                        "session_id": sid,
                        "viewport": { "width": 132 }
                    }
                }),
            )
            .await;
            assert!(read_reply(&mut cr1, 12).await.get("error").is_none());
            rpc_send(
                &mut cw2,
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "ui.attach",
                    "params": {
                        "session_id": sid,
                        "responder": false,
                        "viewport": { "width": 90, "height": 28 }
                    }
                }),
            )
            .await;
            assert!(read_reply(&mut cr2, 4).await.get("error").is_none());
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":5,"method":"ui.detach","params":{"session_id":sid}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 5).await.get("error").is_none());
            assert_eq!(rt.host.ui.width.load(std::sync::atomic::Ordering::Relaxed), 132);
            assert_eq!(rt.host.ui.height.load(std::sync::atomic::Ordering::Relaxed), 40);

            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(5), task2).await.unwrap().unwrap();
            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn multi_client_viewport_restores_remaining_client_on_disconnect() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr1, mut cw1, task1, sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&sid).unwrap();

            // Client 1 attaches with desktop viewport 120x40.
            rpc_send(
                &mut cw1,
                json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "ui.attach",
                    "params": {
                        "session_id": sid,
                        "responder": true,
                        "viewport": { "width": 120, "height": 40 }
                    }
                }),
            )
            .await;
            assert!(read_reply(&mut cr1, 10).await.get("error").is_none());
            assert_eq!(rt.host.ui.width.load(std::sync::atomic::Ordering::Relaxed), 120);
            assert_eq!(rt.host.ui.height.load(std::sync::atomic::Ordering::Relaxed), 40);

            // Client 2 attaches with narrow viewport 45x20.
            let (c2, s2) = tokio::io::duplex(65536);
            let (sr2, sw2) = tokio::io::split(s2);
            let task2 = tokio::task::spawn_local(serve_manager(rpc.clone(), sr2, sw2, true, None, std::future::pending()));
            let (cr2, mut cw2) = tokio::io::split(c2);
            let mut cr2 = BufReader::new(cr2);
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 1).await.get("error").is_none());
            rpc_send(
                &mut cw2,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "ui.attach",
                    "params": {
                        "session_id": sid,
                        "responder": false,
                        "viewport": { "width": 45, "height": 20 }
                    }
                }),
            )
            .await;
            assert!(read_reply(&mut cr2, 2).await.get("error").is_none());
            assert_eq!(rt.host.ui.width.load(std::sync::atomic::Ordering::Relaxed), 45);
            assert_eq!(rt.host.ui.height.load(std::sync::atomic::Ordering::Relaxed), 20);

            // Track ui/resize emissions on abrupt disconnect of Client 2 (no ui.detach sent).
            rt.host
                .lua()
                .load(
                    r#"
                    _G.__resize_count = 0
                    mare.on("ui/resize", function()
                        _G.__resize_count = _G.__resize_count + 1
                    end)
                    "#,
                )
                .exec()
                .unwrap();

            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(5), task2).await.unwrap().unwrap();

            assert_eq!(
                rt.host.ui.width.load(std::sync::atomic::Ordering::Relaxed),
                120,
                "disconnecting narrow client must restore remaining attached client's width"
            );
            assert_eq!(
                rt.host.ui.height.load(std::sync::atomic::Ordering::Relaxed),
                40,
                "disconnecting narrow client must restore remaining attached client's height"
            );
            let resizes: i64 = rt.host.lua().load("return _G.__resize_count").eval().unwrap();
            assert!(resizes >= 1, "restoring viewport on disconnect must emit ui/resize");

            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn in_place_session_switch_clears_stale_ui_shell_snapshot() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr1, mut cw1, task1, old_sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&old_sid).unwrap();

            // Attach Client 1 so the UI mirror is installed and populate shell visual state.
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":10,"method":"ui.attach","params":{"session_id":old_sid,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 10).await.get("error").is_none());

            rt.host.shell.set_widget(&mare_protocol::UiWidgetParams {
                session_id: Some(old_sid.clone()),
                widget_id: "stale-widget".into(),
                slot: "above-editor".into(),
                node: Some(json!({"type":"text","text":"old"})),
                order: 1,
            });
            rt.host.shell.set_status(&mare_protocol::UiStatusParams {
                session_id: Some(old_sid.clone()),
                status_id: "stale-status".into(),
                align: "right".into(),
                node: Some(json!({"type":"text","text":"old"})),
                order: 1,
                keep: false,
            });
            rt.host.shell.set_working(Some("thinking".into()), Some("old".into()), false);
            rt.host.shell.set_overlay(&mare_protocol::UiOverlayParams {
                session_id: Some(old_sid.clone()),
                open: true,
                title: "Stale".into(),
                node: Some(json!({"type":"text","text":"old"})),
                context: None,
                opening_id: None,
            });
            rt.host.shell.set_flag("stale-flag", true);
            rt.host.shell.set_editor_hint("stale hint");

            // Switch session in-place via session service (triggers rekey_host_session).
            let _ = call_service(&rt.host, "session", "switch", vec![json!({"kind":"new"})]).await.unwrap();
            let new_sid = rt
                .host
                .kernel
                .event_log()
                .session_identity()
                .0
                .expect("new session id after in-place switch");
            assert_ne!(new_sid, old_sid);

            // A newly attaching client must not inherit the prior session's shell visuals.
            let (c2, s2) = tokio::io::duplex(65536);
            let (sr2, sw2) = tokio::io::split(s2);
            let task2 = tokio::task::spawn_local(serve_manager(rpc.clone(), sr2, sw2, true, None, std::future::pending()));
            let (cr2, mut cw2) = tokio::io::split(c2);
            let mut cr2 = BufReader::new(cr2);
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 1).await.get("error").is_none());
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":new_sid,"responder":false}}),
            )
            .await;
            let attach = read_reply(&mut cr2, 2).await;
            assert!(attach.get("error").is_none(), "{attach}");
            let snap = &attach["result"]["snapshot"];
            assert!(
                snap.get("widgets").and_then(J::as_array).is_none_or(Vec::is_empty),
                "stale widgets leaked: {snap}"
            );
            assert!(
                !snap
                    .get("statuses")
                    .and_then(J::as_array)
                    .is_some_and(|arr| arr.iter().any(|s| s["status_id"] == "stale-status")),
                "stale status leaked across in-place switch: {snap}"
            );
            assert!(snap.get("working").is_none_or(J::is_null), "stale working leaked: {snap}");
            assert!(
                snap.get("overlays").and_then(J::as_array).is_none_or(Vec::is_empty),
                "stale overlays leaked: {snap}"
            );
            assert!(
                snap.get("flags").and_then(J::as_object).is_none_or(serde_json::Map::is_empty),
                "stale flags leaked: {snap}"
            );
            assert!(snap.get("editor_hint").is_none_or(J::is_null), "stale editor_hint leaked: {snap}");

            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(5), task2).await.unwrap().unwrap();
            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn rekey_session_migrates_suppressed_subscriptions_and_global_registrations_without_session_ctx() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, cr, cw, task, old_sid) = setup_rpc(false).await;
            let rt = rpc.manager.session(&old_sid).unwrap();
            let conn = rpc.connections.borrow().values().find_map(|w| w.upgrade()).expect("active owner connection");

            // Simulate a connection that has NO session_ctxs and NO subscriptions for old_sid
            // (e.g. `session.load { subscribe = false }` or `ui.attach { responder = false }`).
            conn.session_ctxs.borrow_mut().remove(&old_sid);
            conn.subscriptions.borrow_mut().remove(&old_sid);
            conn.suppressed_subscriptions.borrow_mut().insert(old_sid.clone());
            {
                let mut regs = conn.global_registrations.borrow_mut();
                let mut instances = std::collections::BTreeSet::new();
                instances.insert(old_sid.clone());
                regs.by_id.insert(
                    "reg-ui-detach".into(),
                    GlobalRegistrationRecord {
                        scope: ResolvedRegistrationScope::Session(old_sid.clone()),
                        kind: GlobalRegistrationKind::Contract {
                            service: "ui".into(),
                            method: "set_keymap".into(),
                            validated_arguments: json!({}),
                            callback_names: Vec::new(),
                            release_on: mare_kernel::contracts::ReleaseOn::UiDetach,
                        },
                        active_session_instances: instances,
                        confirmed: true,
                    },
                );
            }

            let new_sid = "new-rekeyed-session";
            conn.rekey_session(&old_sid, new_sid, &rt.host);

            assert!(
                conn.suppressed_subscriptions.borrow().contains(new_sid)
                    && !conn.suppressed_subscriptions.borrow().contains(&old_sid),
                "suppressed_subscriptions must migrate from old_sid to new_sid even without session_ctxs/subscriptions"
            );
            {
                let regs = conn.global_registrations.borrow();
                let rec = regs.by_id.get("reg-ui-detach").expect("registration preserved");
                assert!(
                    matches!(&rec.scope, ResolvedRegistrationScope::Session(sid) if sid == new_sid),
                    "session-scoped global registration must migrate to new_sid: {:?}",
                    rec.scope
                );
                assert!(
                    rec.active_session_instances.contains(new_sid) && !rec.active_session_instances.contains(&old_sid),
                    "active_session_instances must migrate to new_sid"
                );
            }

            drop(conn);
            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

/// If the answering RPC client disconnects while a `mare.ui.editor` callback dialog is
/// awaiting a response, `callback_editor_active` must still be reset to `false` so other clients
/// can subsequently open the external editor.
#[tokio::test]
async fn callback_editor_disconnect_releases_callback_editor_active() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr1, mut cw1, task1, sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&sid).unwrap();

            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            let att1 = read_reply(&mut cr1, 2).await;
            assert!(att1.get("error").is_none(), "{att1}");

            let host_for_cb = rt.host.clone();
            let cb_task = tokio::task::spawn_local(async move {
                let _ = host_for_cb
                    .lua()
                    .load(
                        r#"mare.task.select(
                             function() return mare.ui.editor({ title = "cb-abort" }) end,
                             function() mare.task.sleep(100); return "aborted" end
                           )"#,
                    )
                    .eval_async::<mlua::MultiValue>()
                    .await;
            });

            let mut saw_editor_req = false;
            tokio::time::timeout(Duration::from_secs(5), async {
                while !saw_editor_req {
                    let msg = rpc_read(&mut cr1).await;
                    if msg.get("method").and_then(J::as_str) == Some(methods::UI_EDITOR) {
                        saw_editor_req = true;
                    }
                }
            })
            .await
            .expect("client 1 must receive ui.editor callback request");

            // Wait for the select branch to forcibly drop/abort the mare.ui.editor future!
            tokio::time::timeout(Duration::from_secs(5), cb_task).await.unwrap().unwrap();

            let ext_res = rt.host.shell.start_external_editor(Some(&sid), mare_host::ConnId(999));
            assert!(
                ext_res.is_ok(),
                "callback_editor_active must be released after callback future is dropped/aborted: {ext_res:?}"
            );
            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

/// `ui.send_editor` must (1) refuse submitting a shared draft that has non-empty text AND
/// metadata-only attachments when no binary `attachments` payload is supplied, (2) leave the
/// shared draft untouched when explicit override `text` is passed, (3) preserve the shared
/// draft if submission fails, and (4) preserve text restored by an `input/submit` handler via
/// `set_editor(..., { keep_draft = true })` or `{ prepend = true }`.
#[tokio::test]
async fn ui_send_editor_preserves_draft_on_failure_override_and_refuses_nonempty_metadata_only_attachments() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&sid).unwrap();

            // 1. Non-empty draft text + metadata-only attachment + no binary `attachments`.
            rt.host
                .shell
                .update_editor_input(
                    Some(&sid),
                    "check this screenshot".into(),
                    None,
                    None,
                    None,
                    Some(vec![mare_protocol::UiEditorAttachment {
                        attachment_id: "att-nonempty".into(),
                        label: Some("[Image #1]".into()),
                        mime_type: Some("image/png".into()),
                        width: Some(10),
                        height: Some(10),
                    }]),
                )
                .unwrap();
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":20,"method":"ui.send_editor","params":{"session_id":sid}}))
                .await;
            let att_err = read_reply(&mut cr, 20).await;
            assert_eq!(
                att_err["error"]["data"]["code"], "invalid_arguments",
                "non-empty draft with metadata-only attachment must not silently drop attachment: {att_err}"
            );
            let (kept_text, kept_atts) = rt.host.shell.peek_editor();
            assert_eq!(kept_text, "check this screenshot");
            assert_eq!(kept_atts.len(), 1);

            // 2. Explicit override `text` must NOT wipe the host's unsent shared draft.
            rt.host
                .shell
                .update_editor_input(Some(&sid), "unsent shared draft".into(), None, None, None, Some(vec![]))
                .unwrap();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":21,"method":"ui.send_editor","params":{"session_id":sid,"text":"one-off override"}}),
            )
            .await;
            let ov_rep = read_reply(&mut cr, 21).await;
            assert!(ov_rep.get("error").is_none(), "override submit failed: {ov_rep}");
            if let Some(tid) = ov_rep["result"]["result"]["turn_id"].as_str() {
                let _ = call_service(&rt.host, "agent", "wait", vec![json!(tid)]).await;
            }
            assert_eq!(
                rt.host.shell.peek_editor().0,
                "unsent shared draft",
                "explicit override text must not wipe the unsent shared draft"
            );

            // 3. When submit fails, the shared draft must remain intact so the user can retry.
            let agent_tbl = rt.host.service_table("agent").unwrap();
            let fail_fn = rt
                .host
                .lua()
                .load(r#"return function() require("mare_lib").fail("busy", "session switch in progress; retry") end"#)
                .eval::<mlua::Function>()
                .unwrap();
            agent_tbl.set("prompt", fail_fn).unwrap();

            rt.host
                .shell
                .update_editor_input(Some(&sid), "preserve me on fail".into(), None, None, None, Some(vec![]))
                .unwrap();
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":22,"method":"ui.send_editor","params":{"session_id":sid}}))
                .await;
            let fail_rep = read_reply(&mut cr, 22).await;
            assert!(fail_rep.get("error").is_some(), "expected submit failure: {fail_rep}");
            assert_eq!(
                rt.host.shell.peek_editor().0,
                "preserve me on fail",
                "failed ui.send_editor must preserve the shared draft"
            );

            // 4. An `input/submit` handler calling `set_editor(..., { keep_draft = true })` or
            //    `{ prepend = true }` (such as `/fork` or side-conversation rejections) must see
            //    the submitted draft cleared and keep its restored text intact after `ui.send_editor`.
            let ui_tbl = rt.host.service_table("ui").unwrap();
            rt.host.lua().globals().set("TEST_UI_SUBMIT", ui_tbl).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    TEST_UI_SUBMIT:handler("submit", "test-restore-draft", { order = 1 }, function(ev)
                        if ev.text == "/keep-test" then
                            mare.ui.set_editor("restored via keep_draft", { keep_draft = true })
                            return true
                        elseif ev.text == "/prepend-test" then
                            mare.ui.set_editor("restored via prepend", { prepend = true })
                            return true
                        end
                        return false
                    end)
                    "#,
                )
                .exec()
                .unwrap();

            rt.host
                .shell
                .update_editor_input(Some(&sid), "/keep-test".into(), None, None, None, Some(vec![]))
                .unwrap();
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":23,"method":"ui.send_editor","params":{"session_id":sid}}))
                .await;
            let keep_rep = read_reply(&mut cr, 23).await;
            assert!(keep_rep.get("error").is_none(), "keep_draft handler submit failed: {keep_rep}");
            assert_eq!(keep_rep["result"]["handled"], true, "{keep_rep}");
            assert_eq!(
                rt.host.shell.peek_editor().0,
                "restored via keep_draft",
                "handler set_editor(keep_draft=true) must not be clobbered or blocked by submitted draft"
            );

            rt.host
                .shell
                .update_editor_input(Some(&sid), "/prepend-test".into(), None, None, None, Some(vec![]))
                .unwrap();
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":24,"method":"ui.send_editor","params":{"session_id":sid}}))
                .await;
            let prepend_rep = read_reply(&mut cr, 24).await;
            assert!(prepend_rep.get("error").is_none(), "prepend handler submit failed: {prepend_rep}");
            assert_eq!(prepend_rep["result"]["handled"], true, "{prepend_rep}");
            assert_eq!(
                rt.host.shell.peek_editor().0,
                "restored via prepend",
                "handler set_editor(prepend=true) must not be clobbered or doubled with submitted draft"
            );

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

/// Multi-client (`owns_process_lifecycle = false`) responder disconnect path: when the answering
/// client A disconnects while `mare.ui.editor` is awaiting its response, `CallbackEditorGuard`
/// must release `callback_editor_active`, broadcast `external_editor_running = false` to surviving
/// client B, and allow client B to start the external editor.
#[tokio::test]
async fn callback_editor_multi_client_responder_disconnect_releases_lock_and_broadcasts() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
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

            let (c1, s1) = tokio::io::duplex(131072);
            let (sr1, sw1) = tokio::io::split(s1);
            let task1 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr1,
                sw1,
                Principal::Owner,
                false,
                None,
                std::future::pending(),
            ));
            let (cr1, mut cw1) = tokio::io::split(c1);
            let mut cr1 = BufReader::new(cr1);

            let (c2, s2) = tokio::io::duplex(131072);
            let (sr2, sw2) = tokio::io::split(s2);
            let task2 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr2,
                sw2,
                Principal::Owner,
                false,
                None,
                std::future::pending(),
            ));
            let (cr2, mut cw2) = tokio::io::split(c2);
            let mut cr2 = BufReader::new(cr2);

            for (cw, cr, responder) in [(&mut cw1, &mut cr1, true), (&mut cw2, &mut cr2, false)] {
                rpc_send(
                    cw,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "initialize",
                        "params": { "protocol_version": "3.0", "capabilities": { "ui": responder } }
                    }),
                )
                .await;
                assert!(read_reply(cr, 1).await.get("error").is_none());
                rpc_send(
                    cw,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "ui.attach",
                        "params": { "session_id": sid, "responder": responder }
                    }),
                )
                .await;
                assert!(read_reply(cr, 2).await.get("error").is_none());
            }

            let host_for_cb = rt.host.clone();
            let cb_task = tokio::task::spawn_local(async move {
                host_for_cb
                    .lua()
                    .load(r#"return mare.ui.editor({ title = "multi-client-disconnect" })"#)
                    .eval_async::<mlua::MultiValue>()
                    .await
            });

            // Wait until client A (responder) receives the `ui.editor` callback request.
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let msg = rpc_read(&mut cr1).await;
                    if msg.get("method").and_then(J::as_str) == Some(methods::UI_EDITOR) {
                        break;
                    }
                }
            })
            .await
            .expect("client A must receive ui.editor callback request");

            // Drop client A while the callback editor dialog is open; host remains alive.
            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(5), cb_task).await.unwrap().unwrap();

            // Client B must receive an editor-state broadcast with external_editor_running = false.
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let msg = rpc_read(&mut cr2).await;
                    if msg.get("method").and_then(J::as_str) == Some(methods::UI_EDITOR_STATE)
                        && msg["params"]["external_editor_running"] == false
                    {
                        break;
                    }
                }
            })
            .await
            .expect("surviving client B must receive external_editor_running=false broadcast");

            // Client B can now open the external editor via RPC.
            rpc_send(
                &mut cw2,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "ui.set_external_editor",
                    "params": { "session_id": sid, "action": "start" }
                }),
            )
            .await;
            let ext_rep = read_reply(&mut cr2, 3).await;
            assert_eq!(
                ext_rep["result"]["running"], true,
                "client B must be able to start external editor after client A disconnected: {ext_rep}"
            );

            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(5), task2).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn commands_run_tree_completes_navigation_before_returning() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct HomeGuard(Option<std::ffi::OsString>);
            impl Drop for HomeGuard {
                fn drop(&mut self) {
                    // SAFETY: protected by `HOST_LOCK` for the duration of the test.
                    unsafe {
                        match &self.0 {
                            Some(v) => std::env::set_var("MARE_HOME", v),
                            None => std::env::remove_var("MARE_HOME"),
                        }
                    }
                }
            }
            let _guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let prev_home = std::env::var_os("MARE_HOME");
            // SAFETY: protected by `HOST_LOCK` for the duration of the test.
            unsafe { std::env::set_var("MARE_HOME", home.path()) };
            let _home_guard = HomeGuard(prev_home);

            mare_shared::ui::install_hooks(mare_tui::hooks());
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
                args: json!({}),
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
                        "protocol_version": "3.0",
                        "capabilities": { "ui": true, "hooks": true }
                    }
                }),
            )
            .await;
            assert!(read_reply(&mut cr, 1).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "ui.attach",
                    "params": { "session_id": sid, "responder": true }
                }),
            )
            .await;
            assert!(read_reply(&mut cr, 2).await.get("error").is_none());

            for (req_id, text) in [(3, "first turn"), (4, "second turn")] {
                rpc_send(
                    &mut cw,
                    json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "method": "agent.prompt",
                        "params": { "session_id": sid, "input": text }
                    }),
                )
                .await;
                let rep = read_reply(&mut cr, req_id).await;
                let turn_id =
                    rep["result"]["turn_id"].as_str().unwrap_or_else(|| panic!("expected turn_id: {rep}")).to_string();
                let wait_id = req_id + 100;
                rpc_send(
                    &mut cw,
                    json!({
                        "jsonrpc": "2.0",
                        "id": wait_id,
                        "method": "agent.wait",
                        "params": { "session_id": sid, "turn_id": turn_id }
                    }),
                )
                .await;
                let wait_rep = read_reply(&mut cr, wait_id).await;
                assert!(wait_rep.get("error").is_none(), "{wait_rep}");
            }

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "commands.run",
                    "params": { "session_id": sid, "line": "/tree" }
                }),
            )
            .await;

            let mut select_count = 0usize;
            let tree_rep = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let msg = rpc_read(&mut cr).await;
                    if msg.get("method").and_then(J::as_str) == Some(methods::UI_SELECT) {
                        select_count += 1;
                        rpc_send(
                            &mut cw,
                            json!({
                                "jsonrpc": "2.0",
                                "id": msg["id"],
                                "result": { "index": 0 }
                            }),
                        )
                        .await;
                    } else if msg["id"] == 10 {
                        return msg;
                    }
                }
            })
            .await
            .expect("commands.run(/tree) must complete after answering ui.select callbacks");
            assert!(tree_rep.get("error").is_none(), "commands.run(/tree) failed: {tree_rep}");
            assert_eq!(
                select_count, 2,
                "commands.run(/tree) must await both tree picker and branch-summary modals before replying"
            );

            // An immediate session call right after commands.run(/tree) must not race a detached
            // switch (`stale_session`) and must already observe the updated branch state.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "session.list_records",
                    "params": { "session_id": sid, "kind": "test/tree-check" }
                }),
            )
            .await;
            let list_rep = read_reply(&mut cr, 11).await;
            assert!(list_rep.get("error").is_none(), "session.list_records after /tree failed: {list_rep}");

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 12,
                    "method": "agent.list_messages",
                    "params": { "session_id": sid }
                }),
            )
            .await;
            let msgs_rep = read_reply(&mut cr, 12).await;
            assert!(msgs_rep.get("error").is_none(), "{msgs_rep}");
            assert_eq!(
                msgs_rep["result"]["data"].as_array().map(Vec::len),
                Some(0),
                "selecting the first user message must rewind to root (nil leaf) and trim the 4-message branch to 0 before /tree returns: {msgs_rep}"
            );
            assert_eq!(
                rt.host.shell.peek_editor().0,
                "first turn",
                "selecting the first user message via /tree must populate its prompt into the editor"
            );

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

fn remaining_budget(deadline: tokio::time::Instant, stage: &str) -> Duration {
    deadline
        .checked_duration_since(tokio::time::Instant::now())
        .filter(|d| !d.is_zero())
        .unwrap_or_else(|| panic!("test deadline expired before {stage}"))
}

async fn read_reply_before(
    cr: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    id: i64,
    deadline: tokio::time::Instant,
) -> J {
    tokio::time::timeout(remaining_budget(deadline, &format!("reply {id}")), read_reply(cr, id))
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for reply {id}"))
}

#[tokio::test]
async fn rpc_send_editor_slash_command_preserves_resolved_attachments() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, sid) = setup_rpc(true).await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let rt = rpc.manager.session(&sid).unwrap();
            let lua = rt.host.lua();
            let cmds = rt.host.service_table("commands").unwrap();
            lua.globals().set("TEST_CMDS", cmds).unwrap();
            lua.load(
                r#"
                _G.RPC_SLASH_RECEIVED = nil
                TEST_CMDS:register("rpc-img-check", {
                    description = "verify RPC slash command receives resolved attachments",
                    run = function(args, input)
                        _G.RPC_SLASH_RECEIVED = {
                            args = args,
                            content = input and input.content or nil,
                        }
                    end,
                })
                "#,
            )
            .exec()
            .unwrap();

            let png_b64 =
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 77,
                    "method": "ui.send_editor",
                    "params": {
                        "session_id": sid,
                        "text": "/rpc-img-check inspect",
                        "attachments": [
                            { "kind": "image", "mime": "image/png", "data": png_b64 },
                            { "kind": "image", "mime": "image/png", "data": png_b64 }
                        ]
                    }
                }),
            )
            .await;
            let rep = read_reply_before(&mut cr, 77, deadline).await;
            assert!(rep.get("error").is_none(), "ui.send_editor slash command failed: {rep}");

            let received: String = lua.load("return mare.json.encode(_G.RPC_SLASH_RECEIVED)").eval().unwrap();
            let val: J = serde_json::from_str(&received).unwrap();
            assert_eq!(val["args"], "inspect", "slash args mismatch: {val}");
            let parts = val["content"].as_array().expect("content array");
            let img_count = parts
                .iter()
                .filter(|p| p["type"] == "image" && p["mime"] == "image/png" && p["data"] == png_b64)
                .count();
            assert_eq!(
                img_count, 2,
                "RPC ui.send_editor slash submission must preserve exact duplicate image count without dropping or doubling: {val}"
            );

            drop((cw, cr));
            tokio::time::timeout(remaining_budget(deadline, "server shutdown"), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_send_editor_unadmitted_slash_restores_draft_and_attachments() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let host_guard = HOST_LOCK.lock().await;
            let deadline =
                tokio::time::Instant::now() + crate::testkit::scaled_test_timeout(Duration::from_secs(30));
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let prompts_dir = dir.path().join("prompts");
            std::fs::create_dir_all(&prompts_dir).unwrap();
            std::fs::write(
                prompts_dir.join("img-tpl.md"),
                "---\ndescription: inspect attached image\n---\nInspect: $ARGUMENTS\n",
            )
            .unwrap();
            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "enabled": false },
                        "context": { "prompt_dirs": [prompts_dir] }
                    }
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
                        "protocol_version": "3.0",
                        "capabilities": { "ui": true, "hooks": true }
                    }
                }),
            )
            .await;
            let init = read_reply_before(&mut cr, 1, deadline).await;
            assert!(init.get("error").is_none(), "{init}");
            let _guard = host_guard;

            // Attach UI so the RPC shell mirror (`mare.ui.set_editor`) and editor_state broadcasts are active.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 70,
                    "method": "ui.attach",
                    "params": { "session_id": sid, "responder": true }
                }),
            )
            .await;
            let attach_rep = read_reply_before(&mut cr, 70, deadline).await;
            assert!(attach_rep.get("error").is_none(), "ui.attach failed: {attach_rep}");

            // Refuse readiness (`not_sent = true`) so the slash prompt fails before admission.
            let policy = rt.host.service_table("policy").unwrap();
            let agent = rt.host.service_table("agent").unwrap();
            rt.host.lua().globals().set("TEST_POLICY", policy).unwrap();
            rt.host.lua().globals().set("TEST_AGENT", agent).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    _G.READY_CALLS = 0
                    TEST_POLICY:voter("request/ready", function()
                        _G.READY_CALLS = _G.READY_CALLS + 1
                        return { decision = "deny", reason = "model not configured" }
                    end)
                    "#,
                )
                .exec()
                .unwrap();

            let png_b64 =
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

            // Case 1: Stage shared draft with original RPC attachment metadata, then submit via `ui.send_editor`.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 71,
                    "method": "ui.update_editor",
                    "params": {
                        "session_id": sid,
                        "text": "/img-tpl look [Image #1]",
                        "image_markers": ["[Image #1]"],
                        "attachments": [
                            {
                                "attachment_id": "att-1",
                                "label": "[Image #1]",
                                "mime_type": "image/png",
                                "width": 1,
                                "height": 1
                            }
                        ]
                    }
                }),
            )
            .await;
            let upd_rep = read_reply_before(&mut cr, 71, deadline).await;
            assert!(upd_rep.get("error").is_none(), "ui.update_editor failed: {upd_rep}");

            let send_and_wait_restore =
                |id: i64, expected_text: &str| -> (i64, String) { (id, expected_text.to_string()) };
            let (id1, expect1) = send_and_wait_restore(72, "/img-tpl look [Image #1]");
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": id1,
                    "method": "ui.send_editor",
                    "params": {
                        "session_id": sid,
                        "attachments": [
                            { "kind": "image", "mime": "image/png", "data": png_b64 }
                        ]
                    }
                }),
            )
            .await;

            // Collect both the `ui.send_editor` reply and the restored `ui.editor_state` notification
            // regardless of arrival order (the spawned turn rejection can broadcast before or after the RPC reply).
            let mut send_rep: Option<J> = None;
            let mut restored_state: Option<J> = None;
            let mut seen_msgs: Vec<J> = Vec::new();
            let _ = tokio::time::timeout(remaining_budget(deadline, "case 1 restore"), async {
                while send_rep.is_none() || restored_state.is_none() {
                    let msg = rpc_read(&mut cr).await;
                    if msg["id"] == id1 {
                        send_rep = Some(msg);
                    } else if msg["method"] == methods::UI_EDITOR_STATE
                        && msg["params"]["text"].as_str() == Some(expect1.as_str())
                    {
                        restored_state = Some(msg["params"].clone());
                    } else {
                        seen_msgs.push(msg);
                    }
                }
            })
            .await;
            let send_rep = send_rep.unwrap_or_else(|| panic!("missing send_editor reply; seen={seen_msgs:?}"));
            assert!(send_rep.get("error").is_none(), "ui.send_editor failed: {send_rep}");
            assert_eq!(send_rep["result"]["handled"], true, "{send_rep}");
            let restored_state = restored_state.unwrap_or_else(|| {
                panic!("missing restored ui.editor_state; shell={:?}; seen={seen_msgs:?}", rt.host.shell.peek_editor())
            });

            assert_eq!(restored_state["image_markers"], json!(["[Image #1]"]), "{restored_state}");
            assert_eq!(
                restored_state["attachments"],
                json!([{
                    "attachment_id": "att-1",
                    "label": "[Image #1]",
                    "mime_type": "image/png",
                    "width": 1,
                    "height": 1
                }]),
                "unadmitted RPC slash submit must restore original shared-draft attachment metadata: {restored_state}"
            );
            let (shell_text, shell_atts) = rt.host.shell.peek_editor();
            assert_eq!(shell_text, "/img-tpl look [Image #1]");
            assert_eq!(shell_atts.len(), 1);
            assert_eq!(shell_atts[0].attachment_id, "att-1");
            assert_eq!(shell_atts[0].mime_type.as_deref(), Some("image/png"));

            // Case 2: Explicit override `text` + image has no shared `draft_id`, so `not_sent` must NOT
            // overwrite an unrelated shared draft in the host editor.
            rt.host.shell.apply_set_editor(Some(&sid), "unsent shared draft", false, false, Vec::new(), Vec::new());
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 73,
                    "method": "ui.send_editor",
                    "params": {
                        "session_id": sid,
                        "text": "/img-tpl explicit",
                        "attachments": [
                            { "kind": "image", "mime": "image/png", "data": png_b64 }
                        ]
                    }
                }),
            )
            .await;
            let send_rep2 = read_reply_before(&mut cr, 73, deadline).await;
            assert!(send_rep2.get("error").is_none(), "{send_rep2}");
            assert_eq!(send_rep2["result"]["handled"], true, "{send_rep2}");

            // Wait for Case 2's denied turn to settle back to idle before checking
            // post-settlement draft preservation and starting Case 3.
            let rem_ms2 = remaining_budget(deadline, "case 2 completion").as_millis().max(1);
            rt.host
                .lua()
                .load(format!(
                    r#"
                    local deadline = mare.task.clock() + {rem_ms2}
                    while mare.task.clock() < deadline do
                        if (_G.READY_CALLS or 0) >= 2 and not TEST_AGENT:activity().busy then
                            break
                        end
                        mare.task.sleep(10)
                    end
                    assert((_G.READY_CALLS or 0) >= 2 and not TEST_AGENT:activity().busy, "case 2 should settle cleanly")
                    "#
                ))
                .eval_async::<()>()
                .await
                .unwrap();

            assert_eq!(
                rt.host.shell.peek_editor().0,
                "unsent shared draft",
                "explicit RPC slash override must never clobber or prepend onto the shared draft"
            );

            // Case 3: Plain-text shared draft (without attachments) also gets a `PendingDraft` and restores on `not_sent`.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 74,
                    "method": "ui.update_editor",
                    "params": {
                        "session_id": sid,
                        "text": "/img-tpl plain"
                    }
                }),
            )
            .await;
            let upd_plain = read_reply_before(&mut cr, 74, deadline).await;
            assert!(upd_plain.get("error").is_none(), "{upd_plain}");
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 75,
                    "method": "ui.send_editor",
                    "params": { "session_id": sid }
                }),
            )
            .await;
            let mut send_rep3: Option<J> = None;
            let mut restored_plain: Option<J> = None;
            let mut seen_msgs3: Vec<J> = Vec::new();
            let _ = tokio::time::timeout(remaining_budget(deadline, "case 3 plain restore"), async {
                while send_rep3.is_none() || restored_plain.is_none() {
                    let msg = rpc_read(&mut cr).await;
                    if msg["id"] == 75 {
                        send_rep3 = Some(msg);
                    } else if msg["method"] == methods::UI_EDITOR_STATE
                        && msg["params"]["text"].as_str() == Some("/img-tpl plain")
                    {
                        restored_plain = Some(msg["params"].clone());
                    } else {
                        seen_msgs3.push(msg);
                    }
                }
            })
            .await;
            assert!(send_rep3.is_some(), "missing plain send reply; seen={seen_msgs3:?}");
            assert!(restored_plain.is_some(), "missing plain restored ui.editor_state; seen={seen_msgs3:?}");
            assert_eq!(rt.host.shell.peek_editor().0, "/img-tpl plain");

            drop((cw, cr));
            tokio::time::timeout(remaining_budget(deadline, "server shutdown"), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_send_editor_busy_slash_with_image_markers_queues_cleanly() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let host_guard = HOST_LOCK.lock().await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let prompts_dir = dir.path().join("prompts");
            std::fs::create_dir_all(&prompts_dir).unwrap();
            std::fs::write(
                prompts_dir.join("img-tpl.md"),
                "---\ndescription: inspect attached image\n---\nInspect: $ARGUMENTS\n",
            )
            .unwrap();
            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "enabled": false },
                        "context": { "prompt_dirs": [prompts_dir] }
                    }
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
                        "protocol_version": "3.0",
                        "capabilities": { "ui": true, "hooks": true }
                    }
                }),
            )
            .await;
            assert!(read_reply_before(&mut cr, 1, deadline).await.get("error").is_none());
            let _guard = host_guard;

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "ui.attach",
                    "params": { "session_id": sid, "responder": true }
                }),
            )
            .await;
            assert!(read_reply_before(&mut cr, 2, deadline).await.get("error").is_none());

            // Register a gated provider so Turn 1 stays busy while we submit a slash command with image markers.
            let llm = rt.host.service_table("llm").unwrap();
            let agent = rt.host.service_table("agent").unwrap();
            rt.host.lua().globals().set("TEST_LLM", llm).unwrap();
            rt.host.lua().globals().set("TEST_AGENT", agent).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    local started_tx, started_rx = mare.task.channel()
                    local release_tx, release_rx = mare.task.channel()
                    local done2_tx, done2_rx = mare.task.channel()
                    _G.TEST_STARTED_RX = started_rx
                    _G.TEST_RELEASE_TX = release_tx
                    _G.TEST_DONE2_RX = done2_rx
                    _G.TEST_CAPTURED = {}
                    local call_n = 0
                    TEST_LLM:register_provider({
                        provider = "gate",
                        default_model = "m1",
                        is_configured = function() return true end,
                        models = {
                            { model_id = "m1", name = "Gate", context_window = 100000, max_output = 4096 },
                        },
                        stream = function(req, sink)
                            call_n = call_n + 1
                            if call_n == 1 then
                                started_tx:send(true)
                                release_rx:recv()
                            else
                                local last = req.messages[#req.messages]
                                local text, imgs = "", 0
                                for _, b in ipairs(last and last.content or {}) do
                                    if b.type == "text" then text = text .. b.text end
                                    if b.type == "image" then imgs = imgs + 1 end
                                end
                                _G.TEST_CAPTURED[#_G.TEST_CAPTURED + 1] = { text = text, images = imgs }
                                done2_tx:send(true)
                            end
                            sink({ type = "text_delta", delta = "ok" })
                            return {
                                role = "assistant",
                                content = { { type = "text", text = "ok" } },
                                stop_reason = "stop",
                                usage = { input = 1, output = 1, cache_read = 0, cache_write = 0 },
                            }
                        end,
                    })
                    assert(TEST_LLM:set_model("gate/m1"))
                    TEST_AGENT:prompt("hold turn 1 busy")
                    "#,
                )
                .eval_async::<()>()
                .await
                .unwrap();

            let rem_ms = remaining_budget(deadline, "turn 1 stream").as_millis().max(1);
            let started: bool = rt
                .host
                .lua()
                .load(format!(
                    "return mare.task.timeout({rem_ms}, function() return _G.TEST_STARTED_RX:recv() end) == true"
                ))
                .eval_async()
                .await
                .unwrap();
            assert!(started, "turn 1 must enter stream and hold agent busy");

            let png_b64 =
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "ui.update_editor",
                    "params": {
                        "session_id": sid,
                        "text": "/img-tpl queued [Image #1]",
                        "image_markers": ["[Image #1]"],
                        "attachments": [
                            {
                                "attachment_id": "att-busy-1",
                                "label": "[Image #1]",
                                "mime_type": "image/png",
                                "width": 3,
                                "height": 3
                            }
                        ]
                    }
                }),
            )
            .await;
            assert!(read_reply_before(&mut cr, 3, deadline).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "ui.send_editor",
                    "params": {
                        "session_id": sid,
                        "attachments": [
                            { "kind": "image", "mime": "image/png", "data": png_b64 }
                        ]
                    }
                }),
            )
            .await;
            let send_rep = read_reply_before(&mut cr, 4, deadline).await;
            assert!(send_rep.get("error").is_none(), "busy RPC slash submit failed: {send_rep}");
            assert_eq!(send_rep["result"]["handled"], true, "{send_rep}");

            // Wait until the slash command lands in the durable follow-up queue (validates `image_markers` contract).
            let rem_ms = remaining_budget(deadline, "queue landing").as_millis().max(1);
            let queued_json: String = rt
                .host
                .lua()
                .load(format!(
                    r#"
                    local deadline = mare.task.clock() + {rem_ms}
                    while mare.task.clock() < deadline do
                        local q = TEST_AGENT:list_queue().data
                        if #q > 0 then
                            return mare.json.encode(q)
                        end
                        mare.task.sleep(10)
                    end
                    return mare.json.encode(TEST_AGENT:list_queue().data)
                    "#
                ))
                .eval_async()
                .await
                .unwrap();
            let queued: J = serde_json::from_str(&queued_json).unwrap();
            assert_eq!(
                queued.as_array().map(Vec::len),
                Some(1),
                "busy RPC slash command with image markers must queue cleanly without inbox validation failure: {queued}; shell={:?}",
                rt.host.shell.peek_editor()
            );
            assert_eq!(queued[0]["text"], "/img-tpl queued [Image #1]", "{queued}");
            assert_eq!(queued[0]["images"].as_array().map(Vec::len), Some(1), "{queued}");
            assert!(
                rt.host.shell.editor_is_empty(),
                "accepted queued slash submit must not restore draft back into editor"
            );

            // Release Turn 1 and verify the queued slash turn executes with expanded text + image.
            let rem_ms = remaining_budget(deadline, "queued slash execution").as_millis().max(1);
            let captured_json: String = rt
                .host
                .lua()
                .load(format!(
                    r#"
                    _G.TEST_RELEASE_TX:send(true)
                    assert(
                        mare.task.timeout({rem_ms}, function() return _G.TEST_DONE2_RX:recv() end) == true,
                        "timed out waiting for queued slash turn to execute"
                    )
                    return mare.json.encode(_G.TEST_CAPTURED)
                    "#
                ))
                .eval_async()
                .await
                .unwrap();
            let captured: J = serde_json::from_str(&captured_json).unwrap();
            assert_eq!(captured[0]["images"], 1, "{captured}");
            assert!(
                captured[0]["text"].as_str().unwrap_or("").contains("Inspect: queued"),
                "{captured}"
            );

            drop((cw, cr));
            tokio::time::timeout(remaining_budget(deadline, "server shutdown"), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn ui_set_editor_restored_attachment_ids_are_unique_per_submission() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _host_guard, rpc, mut cr, mut cw, task, sid) = setup_rpc(true).await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let rt = rpc.manager.session(&sid).unwrap();

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 70,
                    "method": "ui.attach",
                    "params": { "session_id": sid, "responder": true }
                }),
            )
            .await;
            let attach_rep = read_reply_before(&mut cr, 70, deadline).await;
            assert!(attach_rep.get("error").is_none(), "ui.attach failed: {attach_rep}");

            rt.host
                .lua()
                .load(
                    r#"
                    mare.ui.set_editor("first [Image #1]", {
                        image_markers = { "[Image #1]" },
                        images = { { mime = "image/png" } }
                    })
                    "#,
                )
                .exec()
                .unwrap();
            let (first_text, first_attachments) = rt.host.shell.peek_editor();
            assert_eq!(first_text, "first [Image #1]");
            assert_eq!(first_attachments.len(), 1);
            let first_id = first_attachments[0].attachment_id.clone();

            rt.host
                .lua()
                .load(
                    r#"
                    mare.ui.set_editor("second [Image #1]", {
                        prepend = true,
                        image_markers = { "[Image #1]" },
                        images = { { mime = "image/jpeg" } }
                    })
                    "#,
                )
                .exec()
                .unwrap();
            let (restored_text, restored_attachments) = rt.host.shell.peek_editor();
            assert!(restored_text.contains("second [Image #1]"), "{restored_text}");
            assert!(restored_text.contains("first [Image #1]"), "{restored_text}");
            assert_eq!(restored_attachments.len(), 2);
            assert_ne!(
                restored_attachments[0].attachment_id, first_id,
                "restoring another submission must allocate a new synthetic attachment ID"
            );
            assert_eq!(restored_attachments[0].mime_type.as_deref(), Some("image/jpeg"));
            assert_eq!(restored_attachments[1].mime_type.as_deref(), Some("image/png"));

            drop((cw, cr));
            tokio::time::timeout(remaining_budget(deadline, "server shutdown"), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_send_editor_consecutive_same_text_submissions_never_leak_prior_attachment_id() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let host_guard = HOST_LOCK.lock().await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let prompts_dir = dir.path().join("prompts");
            std::fs::create_dir_all(&prompts_dir).unwrap();
            std::fs::write(
                prompts_dir.join("img-tpl.md"),
                "---\ndescription: inspect attached image\n---\nInspect: $ARGUMENTS\n",
            )
            .unwrap();
            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "enabled": false },
                        "context": { "prompt_dirs": [prompts_dir] }
                    }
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
                        "protocol_version": "3.0",
                        "capabilities": { "ui": true, "hooks": true }
                    }
                }),
            )
            .await;
            assert!(read_reply_before(&mut cr, 1, deadline).await.get("error").is_none());
            let _guard = host_guard;

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "ui.attach",
                    "params": { "session_id": sid, "responder": true }
                }),
            )
            .await;
            assert!(read_reply_before(&mut cr, 2, deadline).await.get("error").is_none());

            let policy = rt.host.service_table("policy").unwrap();
            let agent = rt.host.service_table("agent").unwrap();
            rt.host.lua().globals().set("TEST_POLICY", policy).unwrap();
            rt.host.lua().globals().set("TEST_AGENT", agent).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    _G.DENY_READY = false
                    _G.READY_CALLS = 0
                    TEST_POLICY:voter("request/ready", function()
                        _G.READY_CALLS = _G.READY_CALLS + 1
                        if _G.DENY_READY then
                            return { decision = "deny", reason = "model not configured" }
                        end
                        return nil
                    end)
                    "#,
                )
                .exec()
                .unwrap();

            let png_b64 =
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

            // Submission 1: shared draft with screenshot A (`att-A`, width=11) succeeds.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "ui.update_editor",
                    "params": {
                        "session_id": sid,
                        "text": "/img-tpl look [Image #1]",
                        "image_markers": ["[Image #1]"],
                        "attachments": [
                            {
                                "attachment_id": "att-A",
                                "label": "[Image #1]",
                                "mime_type": "image/png",
                                "width": 11,
                                "height": 11
                            }
                        ]
                    }
                }),
            )
            .await;
            assert!(read_reply_before(&mut cr, 10, deadline).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "ui.send_editor",
                    "params": {
                        "session_id": sid,
                        "attachments": [
                            { "kind": "image", "mime": "image/png", "data": png_b64 }
                        ]
                    }
                }),
            )
            .await;
            assert!(read_reply_before(&mut cr, 11, deadline).await.get("error").is_none());

            // Wait for Turn 1 to finish settling cleanly.
            let rem_ms = remaining_budget(deadline, "turn 1 completion").as_millis().max(1);
            rt.host
                .lua()
                .load(format!(
                    r#"
                    local deadline = mare.task.clock() + {rem_ms}
                    while mare.task.clock() < deadline do
                        if not TEST_AGENT:activity().busy and #TEST_AGENT:list_messages().data >= 2 then
                            break
                        end
                        mare.task.sleep(10)
                    end
                    assert(#TEST_AGENT:list_messages().data >= 2, "turn 1 should have completed")
                    _G.DENY_READY = true
                    "#
                ))
                .eval_async::<()>()
                .await
                .unwrap();

            // Submission 2: explicit text override with the EXACT SAME command text and image B (`image/jpeg`),
            // denied before admission -> explicit override has no `draft_id` and must NOT restore or leak `att-A`.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 12,
                    "method": "ui.send_editor",
                    "params": {
                        "session_id": sid,
                        "text": "/img-tpl look [Image #1]",
                        "attachments": [
                            { "kind": "image", "mime": "image/jpeg", "data": png_b64 }
                        ]
                    }
                }),
            )
            .await;
            let send_rep2 = read_reply_before(&mut cr, 12, deadline).await;
            assert!(send_rep2.get("error").is_none(), "{send_rep2}");
            tokio::task::yield_now().await;
            let (ed_text, ed_atts) = rt.host.shell.peek_editor();
            assert_eq!(ed_text, "");
            assert!(ed_atts.is_empty(), "{ed_atts:?}");

            // Wait for Submission 2's denied turn to settle back to idle before Submission 3 runs.
            let rem_ms2 = remaining_budget(deadline, "submission 2 completion").as_millis().max(1);
            rt.host
                .lua()
                .load(format!(
                    r#"
                    local deadline = mare.task.clock() + {rem_ms2}
                    while mare.task.clock() < deadline do
                        if (_G.READY_CALLS or 0) >= 2 and not TEST_AGENT:activity().busy then
                            break
                        end
                        mare.task.sleep(10)
                    end
                    assert((_G.READY_CALLS or 0) >= 2 and not TEST_AGENT:activity().busy, "submission 2 should settle cleanly")
                    "#
                ))
                .eval_async::<()>()
                .await
                .unwrap();

            // Submission 3: stage shared draft with the EXACT SAME command text and fresh image B metadata
            // (`att-B`, `image/jpeg`, no `width`), submit with image B, denied -> must restore `att-B`
            // and MUST NOT leak Submission 1's `att-A` metadata or `width: 11`.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 13,
                    "method": "ui.update_editor",
                    "params": {
                        "session_id": sid,
                        "text": "/img-tpl look [Image #1]",
                        "image_markers": ["[Image #1]"],
                        "attachments": [
                            {
                                "attachment_id": "att-B",
                                "label": "[Image #1]",
                                "mime_type": "image/jpeg"
                            }
                        ]
                    }
                }),
            )
            .await;
            assert!(read_reply_before(&mut cr, 13, deadline).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 14,
                    "method": "ui.send_editor",
                    "params": {
                        "session_id": sid,
                        "attachments": [
                            { "kind": "image", "mime": "image/jpeg", "data": png_b64 }
                        ]
                    }
                }),
            )
            .await;

            let mut send_rep3: Option<J> = None;
            let mut restored_state: Option<J> = None;
            let mut seen: Vec<J> = Vec::new();
            let _ = tokio::time::timeout(remaining_budget(deadline, "submission 3 restore"), async {
                while send_rep3.is_none() || restored_state.is_none() {
                    let msg = rpc_read(&mut cr).await;
                    if msg["id"] == 14 {
                        send_rep3 = Some(msg);
                    } else if msg["method"] == methods::UI_EDITOR_STATE
                        && msg["params"]["text"].as_str() == Some("/img-tpl look [Image #1]")
                    {
                        restored_state = Some(msg["params"].clone());
                    } else {
                        seen.push(msg);
                    }
                }
            })
            .await;
            assert!(send_rep3.is_some(), "missing reply 14; seen={seen:?}");
            let restored = restored_state.unwrap_or_else(|| {
                panic!("missing restored ui.editor_state; shell={:?}; seen={seen:?}", rt.host.shell.peek_editor())
            });
            assert_eq!(restored["attachments"].as_array().map(Vec::len), Some(1), "{restored}");
            assert_ne!(
                restored["attachments"][0]["attachment_id"], "att-A",
                "second submission must never restore first submission's attachment_id: {restored}"
            );
            assert_eq!(
                restored["attachments"][0]["mime_type"], "image/jpeg",
                "restored attachment must reflect submission 2's image/jpeg payload: {restored}"
            );
            assert!(
                restored["attachments"][0].get("width").is_none_or(J::is_null),
                "restored attachment must not inherit submission 1's width: {restored}"
            );

            drop((cw, cr));
            tokio::time::timeout(remaining_budget(deadline, "server shutdown"), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_draft_claim_and_settle_contract_and_no_private_submit_fields() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, sid) = setup_rpc(true).await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let rt = rpc.manager.session(&sid).unwrap();
            let lua = rt.host.lua();
            let ui_svc = rt.host.service_table("ui").unwrap();
            lua.globals().set("TEST_UI", ui_svc).unwrap();
            lua.globals().set("TEST_CMDS", rt.host.service_table("commands").unwrap()).unwrap();
            lua.globals().set("TEST_C", mare_kernel::test_ctx(&rt.host.kernel).unwrap()).unwrap();
            lua.load(
                r#"
                _G.SUBMIT_OBSERVED = {}
                _G.CMD_DELIVERY_OBSERVED = {}
                TEST_C.cordis:on("input/submit", function(ev)
                    _G.SUBMIT_OBSERVED[#_G.SUBMIT_OBSERVED + 1] = {
                        mode = ev.mode,
                        draft_id = ev.draft_id,
                        has_private_restore = ev._rpc_draft_restore ~= nil,
                        has_private_discard = ev._rpc_draft_discard ~= nil,
                        has_private_claimed = ev._rpc_draft_claimed ~= nil,
                    }
                    if ev.draft_id then
                        -- Claim in handler and keep ownership across input/submit completion.
                        _G.FIRST_CLAIM = TEST_UI:claim_draft(ev.draft_id)
                        _G.SECOND_CLAIM = TEST_UI:claim_draft(ev.draft_id)
                    end
                end)
                TEST_CMDS:register("capture-delivery", {
                    description = "record delivery",
                    run = function(_, input)
                        _G.CMD_DELIVERY_OBSERVED[#_G.CMD_DELIVERY_OBSERVED + 1] = input and input.delivery or nil
                    end,
                })
                "#,
            )
            .exec()
            .unwrap();

            let png_b64 =
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 201,
                    "method": "ui.update_editor",
                    "params": {
                        "session_id": sid,
                        "text": "/capture-delivery staged [Image #1]",
                        "image_markers": ["[Image #1]"],
                        "attachments": [
                            { "attachment_id": "att-claim", "label": "[Image #1]", "mime_type": "image/png" }
                        ]
                    }
                }),
            )
            .await;
            let upd = read_reply_before(&mut cr, 201, deadline).await;
            assert!(upd.get("error").is_none(), "{upd}");

            // Omitting `mode` keeps `ev.mode == nil` and passes `delivery = "auto"` to the command.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 202,
                    "method": "ui.send_editor",
                    "params": {
                        "session_id": sid,
                        "attachments": [{ "kind": "image", "mime": "image/png", "data": png_b64 }]
                    }
                }),
            )
            .await;
            let send1 = read_reply_before(&mut cr, 202, deadline).await;
            assert!(send1.get("error").is_none(), "{send1}");

            let draft_id: String =
                lua.load("return _G.SUBMIT_OBSERVED[1].draft_id").eval().expect("draft_id on input/submit");
            assert!(!draft_id.is_empty());
            assert!(lua.load("return _G.FIRST_CLAIM and _G.FIRST_CLAIM.claimed == true").eval::<bool>().unwrap());
            assert!(lua.load("return _G.SECOND_CLAIM and _G.SECOND_CLAIM.claimed == false").eval::<bool>().unwrap());

            let obs1: String = lua.load("return mare.json.encode(_G.SUBMIT_OBSERVED[1])").eval().unwrap();
            let obs1_json: J = serde_json::from_str(&obs1).unwrap();
            assert!(obs1_json.get("mode").is_none() || obs1_json["mode"].is_null(), "{obs1_json}");
            assert_eq!(obs1_json["has_private_restore"], false);
            assert_eq!(obs1_json["has_private_discard"], false);
            assert_eq!(obs1_json["has_private_claimed"], false);

            // Settle via RPC `ui.settle_draft("restore")`, verify buffer restored and second settle is no-op.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 203,
                    "method": "ui.settle_draft",
                    "params": { "session_id": sid, "draft_id": draft_id, "action": "restore" }
                }),
            )
            .await;
            let settle1 = read_reply_before(&mut cr, 203, deadline).await;
            assert_eq!(settle1["result"]["settled"], true, "{settle1}");
            let (restored_text, restored_atts) = rt.host.shell.peek_editor();
            assert_eq!(restored_text, "/capture-delivery staged [Image #1]");
            assert_eq!(restored_atts.len(), 1);
            assert_eq!(restored_atts[0].attachment_id, "att-claim");

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 204,
                    "method": "ui.settle_draft",
                    "params": { "session_id": sid, "draft_id": draft_id, "action": "discard" }
                }),
            )
            .await;
            let settle2 = read_reply_before(&mut cr, 204, deadline).await;
            assert_eq!(settle2["result"]["settled"], false, "{settle2}");

            // Explicit `mode: "steer"` is preserved through `commands.run` as `delivery = "steer"`.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 205,
                    "method": "ui.send_editor",
                    "params": {
                        "session_id": sid,
                        "text": "/capture-delivery override",
                        "mode": "steer"
                    }
                }),
            )
            .await;
            let send2 = read_reply_before(&mut cr, 205, deadline).await;
            assert!(send2.get("error").is_none(), "{send2}");

            let deliveries: String = lua.load("return mare.json.encode(_G.CMD_DELIVERY_OBSERVED)").eval().unwrap();
            assert_eq!(serde_json::from_str::<J>(&deliveries).unwrap(), json!(["auto", "steer"]));

            drop((cw, cr));
            tokio::time::timeout(remaining_budget(deadline, "server shutdown"), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_send_editor_follow_up_queues_via_prompt_and_busy_settle_cleans_pending_draft() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, sid) = setup_rpc(true).await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let rt = rpc.manager.session(&sid).unwrap();
            let lua = rt.host.lua();
            lua.globals().set("TEST_AGENT", rt.host.service_table("agent").unwrap()).unwrap();
            lua.globals().set("TEST_UI", rt.host.service_table("ui").unwrap()).unwrap();
            lua.globals().set("TEST_CMDS", rt.host.service_table("commands").unwrap()).unwrap();
            // Opened once `ui.set_external_editor` has replied: the settlement below runs under the lock.
            let locked = std::sync::Arc::new(tokio::sync::Notify::new());
            let locked_lua = locked.clone();
            let wait_locked = mare_shared::lua::reg::test_async_fn(lua, move |_, ()| {
                let locked = locked_lua.clone();
                async move {
                    locked.notified().await;
                    Ok(())
                }
            })
            .unwrap();
            lua.globals().set("WAIT_EDITOR_LOCKED", wait_locked).unwrap();
            lua.load(
                r#"
                _G.PROMPT_CALLS = {}
                local orig_prompt = TEST_AGENT.prompt
                TEST_AGENT.prompt = function(self, input, opts)
                    _G.PROMPT_CALLS[#_G.PROMPT_CALLS + 1] = {
                        input = input,
                        when_busy = opts and opts.when_busy or nil,
                        source = opts and opts.source or nil,
                    }
                    return { status = "queued" }
                end
                TEST_CMDS:register("fail-while-locked", {
                    description = "spawn delayed rejection after claiming draft",
                    run = function(_, input)
                        local draft_id = input and input.draft_id
                        local ui_svc = TEST_UI
                        assert(draft_id and ui_svc:claim_draft(draft_id).claimed, "must claim plain draft")
                        -- Simulate failure while external editor lock is active (`busy` on restore).
                        mare.task.spawn(function()
                            WAIT_EDITOR_LOCKED()
                            local ok, err = pcall(ui_svc.settle_draft, ui_svc, draft_id, "restore")
                            _G.BUSY_RESTORE_OK = ok
                            _G.BUSY_RESTORE_CODE = type(err) == "table" and err.code or nil
                            -- Fallback discard cleans the claimed draft even while external editor is active.
                            local dok, dres = pcall(ui_svc.settle_draft, ui_svc, draft_id, "discard")
                            _G.DISCARD_OK = dok and type(dres) == "table" and dres.settled == true
                        end)
                    end,
                })
                _G._ORIG_PROMPT = orig_prompt
                "#,
            )
            .exec()
            .unwrap();

            // 1. `ui.send_editor` with `mode = "follow_up"` must invoke `agent.prompt` with `when_busy = "queue"`.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 210,
                    "method": "ui.send_editor",
                    "params": {
                        "session_id": sid,
                        "text": "queued rpc msg",
                        "mode": "follow_up"
                    }
                }),
            )
            .await;
            let follow_rep = read_reply_before(&mut cr, 210, deadline).await;
            assert!(follow_rep.get("error").is_none(), "{follow_rep}");
            assert_eq!(follow_rep["result"]["result"]["status"], "queued", "{follow_rep}");

            // 2. Local `ui:send_editor(..., { mode = "follow_up" })` fallback (without `mare.ui.frontend`) also queues.
            lua.load(
                r#"
                local saved_fe = mare.ui.frontend
                mare.ui.frontend = nil
                local res = TEST_UI:send_editor("queued local msg", { mode = "follow_up" })
                mare.ui.frontend = saved_fe
                assert(type(res) == "table" and res.result and res.result.status == "queued")
                "#,
            )
            .exec_async()
            .await
            .unwrap();

            let calls_json: String = lua.load("return mare.json.encode(_G.PROMPT_CALLS)").eval().unwrap();
            let calls: J = serde_json::from_str(&calls_json).unwrap();
            assert_eq!(
                calls,
                json!([
                    { "input": "queued rpc msg", "when_busy": "queue", "source": "rpc" },
                    { "input": "queued local msg", "when_busy": "queue", "source": "rpc" }
                ]),
                "{calls}"
            );

            // 3. Plain-text draft under `external_editor` lock triggers `busy` on `restore` and cleans up on `discard`.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 211,
                    "method": "ui.update_editor",
                    "params": { "session_id": sid, "text": "/fail-while-locked" }
                }),
            )
            .await;
            let upd = read_reply_before(&mut cr, 211, deadline).await;
            assert!(upd.get("error").is_none(), "{upd}");
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 212,
                    "method": "ui.send_editor",
                    "params": { "session_id": sid }
                }),
            )
            .await;
            let send = read_reply_before(&mut cr, 212, deadline).await;
            assert!(send.get("error").is_none(), "{send}");
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 213,
                    "method": "ui.set_external_editor",
                    "params": { "session_id": sid, "action": "start" }
                }),
            )
            .await;
            let lock = read_reply_before(&mut cr, 213, deadline).await;
            assert!(lock.get("error").is_none(), "{lock}");
            locked.notify_one();

            let settled = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if lua.load("return _G.DISCARD_OK ~= nil").eval::<bool>().unwrap() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            })
            .await;
            assert!(settled.is_ok(), "timed out waiting for async busy-restore + discard settlement");
            assert!(!lua.load("return _G.BUSY_RESTORE_OK").eval::<bool>().unwrap());
            assert_eq!(lua.load("return _G.BUSY_RESTORE_CODE").eval::<String>().unwrap(), "busy");
            assert!(lua.load("return _G.DISCARD_OK").eval::<bool>().unwrap(), "discard must settle the claimed draft");

            drop((cw, cr));
            tokio::time::timeout(remaining_budget(deadline, "server shutdown"), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_send_editor_cancellation_expires_unclaimed_offer_and_preserves_claimed_offer() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, cr, cw, task, sid) = setup_rpc(true).await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let rt = rpc.manager.session(&sid).unwrap();
            let lua = rt.host.lua().clone();
            let (live_sid, epoch) = rt.host.kernel.event_log().session_identity();
            let live_sid = live_sid.filter(|s| !s.is_empty()).unwrap_or_else(|| sid.clone());

            let entered = std::sync::Arc::new(tokio::sync::Notify::new());
            let release = std::sync::Arc::new(tokio::sync::Notify::new());
            let entered_lua = entered.clone();
            let release_lua = release.clone();
            lua.globals()
                .set(
                    "WAIT_SUBMIT_GATE",
                    mare_shared::lua::reg::test_async_fn(&lua, move |_, ()| {
                        let entered_lua = entered_lua.clone();
                        let release_lua = release_lua.clone();
                        async move {
                            entered_lua.notify_one();
                            release_lua.notified().await;
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals().set("TEST_C", mare_kernel::test_ctx(&rt.host.kernel).unwrap()).unwrap();
            lua.globals().set("TEST_UI", rt.host.service_table("ui").unwrap()).unwrap();

            lua.load(
                r#"
                _G.SHOULD_CLAIM = false
                _G.LAST_DRAFT_ID = nil
                TEST_C.cordis:on("input/submit", function(ev)
                    _G.LAST_DRAFT_ID = ev.draft_id
                    if _G.SHOULD_CLAIM and ev.draft_id then
                        local res = TEST_UI:claim_draft(ev.draft_id)
                        assert(res and res.claimed == true)
                    end
                    WAIT_SUBMIT_GATE()
                end)
                "#,
            )
            .exec()
            .unwrap();

            // Case 1: Cancel/drop `rpc_send_editor` while `input/submit` is suspended and offer is unclaimed.
            rt.host.shell.apply_set_editor(Some(&sid), "unclaimed cancelled draft", false, false, vec![], vec![]);
            {
                let mut send_fut =
                    std::pin::pin!(super::ui_bridge::rpc_send_editor(&rpc, &rt.host, &sid, None, None, None, false));
                tokio::select! {
                    biased;
                    _ = entered.notified() => {}
                    _ = &mut send_fut => panic!("send_editor should suspend on WAIT_SUBMIT_GATE"),
                }
                // `send_fut` dropped here -> DraftOfferGuard::drop must expire the unclaimed offer.
            }
            release.notify_waiters();
            tokio::task::yield_now().await;

            let unclaimed_id: String = lua.load("return _G.LAST_DRAFT_ID").eval().unwrap();
            assert!(!unclaimed_id.is_empty());
            assert!(
                !rt.host.shell.claim_draft(&live_sid, &epoch, &mare_host::ui_shell::DraftId(unclaimed_id)),
                "unclaimed offer must expire when rpc_send_editor future is cancelled"
            );
            assert_eq!(
                rt.host.shell.peek_editor().0,
                "unclaimed cancelled draft",
                "cancelling rpc_send_editor before offer claim must restore cleared draft if unchanged"
            );

            // Case 2: Cancel/drop `rpc_send_editor` AFTER a handler claimed the offer -> must stay Claimed.
            lua.load("_G.SHOULD_CLAIM = true; _G.LAST_DRAFT_ID = nil").exec().unwrap();
            rt.host.shell.apply_set_editor(Some(&sid), "claimed cancelled draft", false, false, vec![], vec![]);
            {
                let mut send_fut =
                    std::pin::pin!(super::ui_bridge::rpc_send_editor(&rpc, &rt.host, &sid, None, None, None, false));
                tokio::select! {
                    biased;
                    _ = entered.notified() => {}
                    _ = &mut send_fut => panic!("send_editor should suspend on WAIT_SUBMIT_GATE"),
                }
            }
            release.notify_waiters();
            tokio::task::yield_now().await;

            let claimed_id: String = lua.load("return _G.LAST_DRAFT_ID").eval().unwrap();
            assert!(!claimed_id.is_empty());
            let settled = rt
                .host
                .shell
                .settle_draft(
                    &live_sid,
                    &epoch,
                    &mare_host::ui_shell::DraftId(claimed_id),
                    mare_host::ui_shell::DraftAction::Restore,
                )
                .unwrap();
            assert!(
                settled.is_some(),
                "already-claimed draft offer must remain intact when rpc_send_editor is cancelled"
            );
            let (ed_text, _) = rt.host.shell.peek_editor();
            assert_eq!(ed_text, "claimed cancelled draft");

            drop((cw, cr));
            tokio::time::timeout(remaining_budget(deadline, "server shutdown"), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_slash_claim_to_spawn_pre_first_poll_abort_settles_draft() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let host_guard = HOST_LOCK.lock().await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let prompts_dir = dir.path().join("prompts");
            std::fs::create_dir_all(&prompts_dir).unwrap();
            std::fs::write(
                prompts_dir.join("abort-prepoll.md"),
                "---\ndescription: prompt template for pre-poll abort test\n---\nExpanded: $ARGUMENTS\n",
            )
            .unwrap();
            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {
                        "permissions": { "enabled": false },
                        "context": { "prompt_dirs": [prompts_dir] }
                    }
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
                        "protocol_version": "3.0",
                        "capabilities": { "ui": true, "hooks": true }
                    }
                }),
            )
            .await;
            assert!(read_reply_before(&mut cr, 1, deadline).await.get("error").is_none());
            let _guard = host_guard;

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "ui.attach",
                    "params": { "session_id": sid, "responder": true }
                }),
            )
            .await;
            assert!(read_reply_before(&mut cr, 2, deadline).await.get("error").is_none());

            let lua = rt.host.lua().clone();
            let (live_sid, epoch) = {
                let (s, e) = rt.host.kernel.event_log().session_identity();
                (s.filter(|id| !id.is_empty()).unwrap_or_else(|| sid.clone()), e)
            };
            lua.globals().set("TEST_UI", rt.host.service_table("ui").unwrap()).unwrap();
            lua.globals().set("TEST_AGENT", rt.host.service_table("agent").unwrap()).unwrap();

            // Intercept `claim_draft` -> arm one-shot `mare.task.spawn` abort so the spawned
            // `slash.lua` body task is aborted immediately before its first poll.
            lua.load(
                r#"
                _G.ABORT_NEXT_SLASH_SPAWN = false
                _G.SLASH_AGENT_CALLED = false
                _G.CAPTURED_DRAFT_ID = nil
                local orig_prompt = TEST_AGENT.prompt
                TEST_AGENT.prompt = function(self, ...)
                    _G.SLASH_AGENT_CALLED = true
                    return orig_prompt(self, ...)
                end
                local orig_claim = TEST_UI.claim_draft
                TEST_UI.claim_draft = function(self, draft_id)
                    _G.CAPTURED_DRAFT_ID = draft_id
                    local res = orig_claim(self, draft_id)
                    _G.ABORT_NEXT_SLASH_SPAWN = true
                    return res
                end
                local orig_spawn = mare.task.spawn
                mare.task.spawn = function(fn, ...)
                    local h = orig_spawn(fn, ...)
                    if _G.ABORT_NEXT_SLASH_SPAWN then
                        _G.ABORT_NEXT_SLASH_SPAWN = false
                        h:abort()
                    end
                    return h
                end
                "#,
            )
            .exec()
            .unwrap();

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 301,
                    "method": "ui.update_editor",
                    "params": { "session_id": sid, "text": "/abort-prepoll keep me" }
                }),
            )
            .await;
            let upd = read_reply_before(&mut cr, 301, deadline).await;
            assert!(upd.get("error").is_none(), "{upd}");

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 302,
                    "method": "ui.send_editor",
                    "params": { "session_id": sid }
                }),
            )
            .await;
            let send = read_reply_before(&mut cr, 302, deadline).await;
            assert!(send.get("error").is_none(), "{send}");

            // Let the watcher task observe `h:abort()` and run fallback settlement.
            let settled = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let (ed_text, _) = rt.host.shell.peek_editor();
                    if ed_text == "/abort-prepoll keep me" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            })
            .await;
            assert!(settled.is_ok(), "pre-first-poll aborted slash task must restore claimed draft");
            assert!(
                !lua.load("return _G.SLASH_AGENT_CALLED").eval::<bool>().unwrap(),
                "aborted pre-first-poll slash task must never invoke agent:prompt"
            );

            let draft_id: String = lua.load("return tostring(_G.CAPTURED_DRAFT_ID or '')").eval().unwrap();
            assert!(!draft_id.is_empty());
            assert!(
                matches!(
                    rt.host.shell.settle_draft(
                        &live_sid,
                        &epoch,
                        &mare_host::ui_shell::DraftId(draft_id),
                        mare_host::ui_shell::DraftAction::Discard
                    ),
                    Ok(None)
                ),
                "claimed draft must not leak after pre-first-poll abort"
            );

            drop((cw, cr));
            tokio::time::timeout(remaining_budget(deadline, "server shutdown"), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_send_editor_busy_cas_preserves_concurrent_draft_and_cancellation_respects_newer_edit() {
    const PNG_1X1: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 31, 21,
        196, 137, 0, 0, 0, 10, 73, 68, 65, 84, 120, 156, 99, 0, 1, 0, 0, 5, 0, 1, 13, 10, 45, 180, 0, 0, 0, 0, 73, 69,
        78, 68, 174, 66, 96, 130,
    ];
    tokio::task::LocalSet::new()
        .run_until(async {
            struct HomeGuard(Option<std::ffi::OsString>);
            impl Drop for HomeGuard {
                fn drop(&mut self) {
                    unsafe {
                        match &self.0 {
                            Some(v) => std::env::set_var("MARE_HOME", v),
                            None => std::env::remove_var("MARE_HOME"),
                        }
                    }
                }
            }
            let _guard = HOST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let prev_home = std::env::var_os("MARE_HOME");
            unsafe { std::env::set_var("MARE_HOME", home.path()) };
            let _home_guard = HomeGuard(prev_home);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "preset": "auto" } }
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
            std::fs::write(rt.host.cwd.join("att-busy.png"), PNG_1X1).unwrap();

            // Connect a client with both `ui` and `callbacks` so `hooks.subscribe("tool/before")`
            // deterministically pauses `read_policy_image` inside `ui.send_editor`.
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
                    "params": { "protocol_version": "3.0", "capabilities": { "ui": true, "callbacks": true } }
                }),
            )
            .await;
            assert!(read_reply_before(&mut cr, 1, deadline).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "ui.attach",
                    "params": { "session_id": sid, "responder": true }
                }),
            )
            .await;
            assert!(read_reply_before(&mut cr, 2, deadline).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "hooks.subscribe",
                    "params": { "scope": "all", "event": "tool/before", "callbacks": ["handle"] }
                }),
            )
            .await;
            assert!(read_reply_before(&mut cr, 3, deadline).await.get("error").is_none());

            // 1. Mutating editor draft while `ui.send_editor` resolves path attachment fails with `busy` CAS.
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "ui.update_editor",
                    "params": { "session_id": sid, "text": "initial draft" }
                }),
            )
            .await;
            assert!(read_reply_before(&mut cr, 10, deadline).await.get("error").is_none());

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "ui.send_editor",
                    "params": {
                        "session_id": sid,
                        "attachments": [{ "kind": "image", "path": "att-busy.png" }]
                    }
                }),
            )
            .await;
            let cb_req = loop {
                let msg =
                    tokio::time::timeout(remaining_budget(deadline, "callback.call"), rpc_read(&mut cr)).await.unwrap();
                if msg["method"] == "callback.call" {
                    break msg;
                }
                if msg["id"] == 11 {
                    panic!("ui.send_editor id=11 returned unexpectedly before callback.call: {msg}");
                }
            };

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 12,
                    "method": "ui.update_editor",
                    "params": { "session_id": sid, "text": "concurrent edit wins" }
                }),
            )
            .await;
            let upd = read_reply_before(&mut cr, 12, deadline).await;
            assert!(upd.get("error").is_none(), "{upd}");

            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": cb_req["id"],
                    "result": { "value": { "decision": "allow" } }
                }),
            )
            .await;
            let send_rep = read_reply_before(&mut cr, 11, deadline).await;
            assert_eq!(send_rep["error"]["data"]["code"], "busy", "expected busy CAS failure: {send_rep}");
            assert_eq!(rt.host.shell.peek_editor().0, "concurrent edit wins");

            // 2. Cancelling unclaimed `rpc_send_editor` does NOT overwrite a newer editor edit made mid-submit.
            let entered = std::sync::Arc::new(tokio::sync::Notify::new());
            let release = std::sync::Arc::new(tokio::sync::Notify::new());
            let entered_lua = entered.clone();
            let release_lua = release.clone();
            let lua = rt.host.lua().clone();
            lua.globals()
                .set(
                    "WAIT_NEWER_EDIT_GATE",
                    mare_shared::lua::reg::test_async_fn(&lua, move |_, ()| {
                        let entered_lua = entered_lua.clone();
                        let release_lua = release_lua.clone();
                        async move {
                            entered_lua.notify_one();
                            release_lua.notified().await;
                            Ok(())
                        }
                    })
                    .unwrap(),
                )
                .unwrap();
            lua.globals().set("TEST_C2", mare_kernel::test_ctx(&rt.host.kernel).unwrap()).unwrap();
            lua.load(
                r#"
                TEST_C2.cordis:on("input/submit", function()
                    WAIT_NEWER_EDIT_GATE()
                end)
                "#,
            )
            .exec()
            .unwrap();

            rt.host.shell.apply_set_editor(Some(&sid), "stale draft before cancel", false, false, vec![], vec![]);
            {
                let mut send_fut =
                    std::pin::pin!(super::ui_bridge::rpc_send_editor(&rpc, &rt.host, &sid, None, None, None, false));
                tokio::select! {
                    biased;
                    _ = entered.notified() => {}
                    _ = &mut send_fut => panic!("send_editor should suspend on WAIT_NEWER_EDIT_GATE"),
                }
                rt.host.shell.apply_set_editor(Some(&sid), "newer edit during submit", false, false, vec![], vec![]);
            }
            release.notify_waiters();
            tokio::task::yield_now().await;
            assert_eq!(
                rt.host.shell.peek_editor().0,
                "newer edit during submit",
                "cancelling rpc_send_editor must never overwrite a newer editor edit"
            );

            drop((cw, cr));
            tokio::time::timeout(remaining_budget(deadline, "server shutdown"), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_ui_attach_race_with_detach_does_not_reinsert_client() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, _cr0, _cw0, task0, sid) = setup_rpc(false).await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let rt = rpc.manager.session(&sid).unwrap();

            let entered = std::sync::Arc::new(tokio::sync::Notify::new());
            let release = std::sync::Arc::new(tokio::sync::Notify::new());
            let gate_armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let entered_cb = entered.clone();
            let release_cb = release.clone();
            let armed_cb = gate_armed.clone();
            let hold_fn = mare_shared::lua::reg::test_async_fn(rt.host.lua(), move |_, _ev: mlua::Value| {
                let entered_cb = entered_cb.clone();
                let release_cb = release_cb.clone();
                let armed_cb = armed_cb.clone();
                async move {
                    if armed_cb.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        entered_cb.notify_one();
                        release_cb.notified().await;
                    }
                    Ok(true)
                }
            })
            .unwrap();
            rt.host.lua().load("local f = ...; mare.on('ui/resize', f)").call::<()>(hold_fn).unwrap();

            let (client1, server1) = tokio::io::duplex(131072);
            let (sr1, sw1) = tokio::io::split(server1);
            let task1 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr1,
                sw1,
                Principal::Owner,
                false,
                None,
                std::future::pending(),
            ));
            let (cr1, mut cw1) = tokio::io::split(client1);
            let mut cr1 = BufReader::new(cr1);
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}}),
            )
            .await;
            assert!(read_reply_before(&mut cr1, 1, deadline).await.get("error").is_none());

            // Attach once without viewport to record conn1_id cleanly via answerer.holder().
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert!(read_reply_before(&mut cr1, 2, deadline).await.get("error").is_none());
            let conn1_id = rt.host.answerer.holder().expect("conn1 must hold responder");
            assert!(rt.host.shell.is_attached(conn1_id));

            // Case 1: `ui.attach` with viewport suspends inside `ui/resize`, `ui.detach` runs concurrently.
            gate_armed.store(true, std::sync::atomic::Ordering::SeqCst);
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":10,"method":"ui.attach","params":{"session_id":sid,"responder":true,"viewport":{"width":120,"height":40}}}),
            )
            .await;
            tokio::time::timeout(remaining_budget(deadline, "ui/resize entered"), entered.notified()).await.unwrap();

            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":11,"method":"ui.detach","params":{"session_id":sid}}),
            )
            .await;
            let detach_rep = read_reply_before(&mut cr1, 11, deadline).await;
            assert!(detach_rep.get("error").is_none(), "{detach_rep}");
            assert!(!rt.host.shell.is_attached(conn1_id));
            assert!(rt.host.answerer.holder().is_none());

            release.notify_waiters();
            let attach_rep = read_reply_before(&mut cr1, 10, deadline).await;
            assert_eq!(attach_rep["error"]["data"]["code"], "cancelled", "expected cancelled attach: {attach_rep}");
            assert!(!rt.host.shell.is_attached(conn1_id), "detached client must not be re-inserted");
            assert!(rt.host.answerer.holder().is_none(), "detached client must not re-acquire responder");

            // Case 2: `ui.attach` with viewport suspends inside `ui/resize`, then client disconnects on EOF.
            gate_armed.store(true, std::sync::atomic::Ordering::SeqCst);
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":20,"method":"ui.attach","params":{"session_id":sid,"responder":true,"viewport":{"width":100,"height":30}}}),
            )
            .await;
            tokio::time::timeout(remaining_budget(deadline, "ui/resize entered 2"), entered.notified()).await.unwrap();
            drop((cw1, cr1));
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            release.notify_waiters();
            tokio::time::timeout(remaining_budget(deadline, "conn1 shutdown"), task1).await.unwrap().unwrap();
            assert!(!rt.host.shell.is_attached(conn1_id), "closed client must not remain attached");
            assert!(rt.host.answerer.holder().is_none(), "closed client must not hold responder");

            drop((_cw0, _cr0));
            tokio::time::timeout(remaining_budget(deadline, "server shutdown"), task0).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn single_overlay_slot_and_responder_close_overlay_prevent_stale_reload_reopen() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr1, mut cw1, task1, sid) = setup_rpc(true).await;

            // Attach conn1 as the active UI responder for `sid`.
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            let attach1 = read_reply(&mut cr1, 2).await;
            assert!(attach1["error"].is_null(), "{attach1}");

            // Attach conn2 as a read-only non-responder viewer on the same live session.
            let (c2, s2) = tokio::io::duplex(131072);
            let (sr2, sw2) = tokio::io::split(s2);
            let task2 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr2,
                sw2,
                Principal::Owner,
                false,
                None,
                std::future::pending(),
            ));
            let (cr2, mut cw2) = tokio::io::split(c2);
            let mut cr2 = BufReader::new(cr2);
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 1).await["error"].is_null());
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":false}}),
            )
            .await;
            let attach2 = read_reply(&mut cr2, 2).await;
            assert!(attach2["error"].is_null(), "{attach2}");

            // Open `/help` through `commands.run`, capturing its `ui.overlay` broadcast + opening_id.
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":3,"method":"commands.run","params":{"session_id":sid,"line":"/help"}}),
            )
            .await;
            let mut help_overlay = None;
            let mut cmd_ok = false;
            for _ in 0..30 {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr1)).await.unwrap();
                if m.get("id") == Some(&json!(3)) {
                    assert!(m["error"].is_null(), "/help failed: {m}");
                    cmd_ok = true;
                } else if m["method"] == "ui.overlay" && m["params"]["open"] == true {
                    help_overlay = Some(m["params"].clone());
                }
                if cmd_ok && help_overlay.is_some() {
                    break;
                }
            }
            let help_ov = help_overlay.expect("expected ui.overlay from /help");
            let help_title = help_ov["title"].as_str().unwrap().to_string();
            let help_id = help_ov["opening_id"].as_str().expect("help opening_id").to_string();

            // Non-responder viewer cannot mutate host overlay state via `ui.close_overlay`.
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":3,"method":"ui.close_overlay","params":{"session_id":sid,"title":help_title,"opening_id":help_id}}),
            )
            .await;
            let viewer_close = read_reply(&mut cr2, 3).await;
            assert_eq!(
                viewer_close["error"]["data"]["code"], "denied",
                "non-responder must be denied ui.close_overlay: {viewer_close}"
            );

            // Emit a second overlay via Lua; single-slot retention must replace the first overlay.
            let rt = rpc.manager.session(&sid).unwrap();
            rt.host
                .lua()
                .load(r#"mare.ui.overlay("Status", mare.ui.Block({ mare.ui.Line("ok") }, { title = "Status" }))"#)
                .exec()
                .unwrap();
            let status_ov = loop {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr1)).await.unwrap();
                if m["method"] == "ui.overlay" && m["params"]["title"] == "Status" {
                    break m["params"].clone();
                }
            };
            let status_id = status_ov["opening_id"].as_str().expect("status opening_id").to_string();
            assert_ne!(status_id, help_id);

            // Attach conn3 briefly to verify single-slot snapshot only holds "Status" (not "Help").
            let (c3, s3) = tokio::io::duplex(131072);
            let (sr3, sw3) = tokio::io::split(s3);
            let task3 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr3,
                sw3,
                Principal::Owner,
                false,
                None,
                std::future::pending(),
            ));
            let (cr3, mut cw3) = tokio::io::split(c3);
            let mut cr3 = BufReader::new(cr3);
            rpc_send(
                &mut cw3,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr3, 1).await["error"].is_null());
            rpc_send(
                &mut cw3,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":false}}),
            )
            .await;
            let snap_before_close = read_reply(&mut cr3, 2).await;
            let ovs = snap_before_close["result"]["snapshot"]["overlays"].as_array().unwrap();
            assert_eq!(ovs.len(), 1, "expected single retained overlay: {ovs:?}");
            assert_eq!(ovs[0]["title"], "Status");
            assert_eq!(ovs[0]["opening_id"], status_id);
            drop((cw3, cr3));
            tokio::time::timeout(Duration::from_secs(5), task3).await.unwrap().unwrap();

            // Delayed close carrying stale `help_id` must NOT close newly opened "Status".
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":4,"method":"ui.close_overlay","params":{"session_id":sid,"title":"Status","opening_id":help_id}}),
            )
            .await;
            let stale_close = read_reply(&mut cr1, 4).await;
            assert_eq!(stale_close["result"]["closed"], false, "{stale_close}");

            // Responder close with matching `opening_id` clears the slot and broadcasts open=false.
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":5,"method":"ui.close_overlay","params":{"session_id":sid,"title":"Status","opening_id":status_id}}),
            )
            .await;
            let close_ok = read_reply(&mut cr1, 5).await;
            assert_eq!(close_ok["result"]["closed"], true, "{close_ok}");
            assert_eq!(close_ok["result"]["title"], "Status");
            assert_eq!(close_ok["result"]["opening_id"], status_id);

            let viewer_saw_close = loop {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr2)).await.unwrap();
                if m["method"] == "ui.overlay" && m["params"]["open"] == false {
                    break m["params"].clone();
                }
            };
            assert_eq!(viewer_saw_close["title"], "Status");
            assert_eq!(viewer_saw_close["opening_id"], status_id);

            // Re-open `/help`, close `/help` via `ui.close_overlay` without title, then fresh `ui.attach`
            // on the SAME live session ID must see an empty `snapshot.overlays`.
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":6,"method":"commands.run","params":{"session_id":sid,"line":"/help"}}),
            )
            .await;
            let help2_id = loop {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr1))
                    .await
                    .expect("timed out waiting for help2 overlay broadcast");
                eprintln!("[help2 frame] {m}");
                if m.get("id") == Some(&json!(6)) && m["error"].is_object() {
                    panic!("/help 2 failed: {m}");
                }
                if m["method"] == "ui.overlay" && m["params"]["open"] == true {
                    break m["params"]["opening_id"].as_str().unwrap().to_string();
                }
            };
            let _ = read_reply(&mut cr1, 6).await;
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":7,"method":"ui.close_overlay","params":{"session_id":sid,"opening_id":help2_id}}),
            )
            .await;
            let closed_help = read_reply(&mut cr1, 7).await;
            assert_eq!(closed_help["result"]["closed"], true, "{closed_help}");

            // Fresh ui.attach on the SAME live session ID (reload simulation).
            let (c4, s4) = tokio::io::duplex(131072);
            let (sr4, sw4) = tokio::io::split(s4);
            let task4 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr4,
                sw4,
                Principal::Owner,
                false,
                None,
                std::future::pending(),
            ));
            let (cr4, mut cw4) = tokio::io::split(c4);
            let mut cr4 = BufReader::new(cr4);
            rpc_send(
                &mut cw4,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr4, 1).await["error"].is_null());
            rpc_send(
                &mut cw4,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":false}}),
            )
            .await;
            let reattach = read_reply(&mut cr4, 2).await;
            assert!(reattach["error"].is_null(), "{reattach}");
            assert!(
                reattach["result"]["snapshot"]["overlays"].as_array().is_none_or(Vec::is_empty),
                "reattaching after ui.close_overlay must return empty overlays: {reattach}"
            );

            drop((cw4, cr4));
            tokio::time::timeout(Duration::from_secs(5), task4).await.unwrap().unwrap();
            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(5), task2).await.unwrap().unwrap();
            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(5), task1).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

/// `#781` follow-up: `ui.questions` (`ask_user_question`) and `ui.select` (plan review) must survive
/// both transient transport drops/reloads (within reconnect grace) and live multi-tab responder
/// handovers (`ui.attach` / `initialize`), while failing closed on explicit withdrawal, `ui.detach`,
/// abort/cancel, and reconnect grace expiry.
#[tokio::test]
async fn questions_and_select_survive_transient_disconnect_and_tab_handover() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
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
            rpc.set_approval_reconnect_grace(Duration::from_secs(3));

            let cmds = rt.host.service_table("commands").unwrap();
            rt.host.lua().globals().set("TEST_CMDS", cmds).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    TEST_CMDS:register("ask-q", {
                        run = function()
                            local ans, err = mare.ui.questions({
                                title = "Need clarification",
                                questions = {{
                                    question_id = "q1",
                                    header = "Approach",
                                    question = "Which path?",
                                    options = {{ label = "Alpha" }, { label = "Beta" }},
                                }},
                            })
                            return { ans = ans, err = err }
                        end,
                    })
                    TEST_CMDS:register("ask-plan", {
                        run = function()
                            local idx, _, key, _, item_id = mare.ui.select({
                                title = "Review plan",
                                body = "Step 1\nStep 2",
                                items = {
                                    { item_id = "approve", label = "Approve plan" },
                                    { item_id = "revise", label = "Revise plan" },
                                },
                            })
                            return { idx = idx, key = key, item_id = item_id }
                        end,
                    })
                    "#,
                )
                .exec()
                .unwrap();

            let spawn_web_conn = |rpc: &Rc<RpcRuntime>| {
                let (client, server) = tokio::io::duplex(131072);
                let (sr, sw) = tokio::io::split(server);
                let task = tokio::task::spawn_local(super::serve::serve_inner(
                    rpc.clone(),
                    sr,
                    sw,
                    Principal::Owner,
                    false,
                    None,
                    std::future::pending(),
                ));
                let (cr, cw) = tokio::io::split(client);
                (task, BufReader::new(cr), cw)
            };

            // Primary controller sends commands & remains connected.
            let (c_ctrl, s_ctrl) = tokio::io::duplex(131072);
            let (sr_ctrl, sw_ctrl) = tokio::io::split(s_ctrl);
            let task_ctrl = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr_ctrl,
                sw_ctrl,
                Principal::Owner,
                true,
                None,
                std::future::pending(),
            ));
            let (cr_ctrl, mut cw_ctrl) = tokio::io::split(c_ctrl);
            let mut cr_ctrl = BufReader::new(cr_ctrl);
            rpc_send(
                &mut cw_ctrl,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr_ctrl, 1).await["error"].is_null());

            // 1. Tab 1 attaches as responder; ask-q delivers ui.questions -> Tab 1 disconnects transiently -> Tab 2 reconnects.
            let (task1, mut cr1, mut cw1) = spawn_web_conn(&rpc);
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 1).await["error"].is_null());
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 2).await["error"].is_null());

            rpc_send(
                &mut cw_ctrl,
                json!({"jsonrpc":"2.0","id":10,"method":"commands.run","params":{"session_id":sid,"line":"/ask-q"}}),
            )
            .await;
            let q_req1 = loop {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr1)).await.unwrap();
                if m["method"] == "ui.questions" {
                    break m;
                }
            };
            assert!(q_req1["id"].is_number() || q_req1["id"].is_string());

            // Simulate transient WebSocket disconnect / page reload on Tab 1.
            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(2), task1).await.unwrap().unwrap();

            // Tab 2 reconnects via initialize + ui.attach(responder=true): ui.attach reply MUST precede re-offered ui.questions.
            let (task2, mut cr2, mut cw2) = spawn_web_conn(&rpc);
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 1).await["error"].is_null());
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            let attach2 = read_reply(&mut cr2, 2).await;
            assert!(attach2["error"].is_null(), "{attach2}");

            let q_req2 = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let m = rpc_read(&mut cr2).await;
                    if m["method"] == "ui.questions" {
                        break m;
                    }
                }
            })
            .await
            .expect("ui.questions must be re-offered to reattached tab2");
            rpc_send(
                &mut cw2,
                json!({
                    "jsonrpc":"2.0",
                    "id":q_req2["id"],
                    "result":{"answers":{"q1":{"selected":["Alpha"]}},"dismissed":false}
                }),
            )
            .await;
            let cmd_q_res = read_reply(&mut cr_ctrl, 10).await;
            assert!(cmd_q_res["error"].is_null(), "/ask-q failed: {cmd_q_res}");
            assert_eq!(cmd_q_res["result"]["result"]["ans"]["answers"]["q1"]["selected"], json!(["Alpha"]), "{cmd_q_res}");

            // 2. Live multi-tab handover mid-ui.select (plan review): Tab 2 holds prompt -> Tab 3 takes responder ->
            //    Tab 2 receives $/cancel_request AND Tab 3 receives re-offered ui.select AFTER its ui.attach reply.
            rpc_send(
                &mut cw_ctrl,
                json!({"jsonrpc":"2.0","id":11,"method":"commands.run","params":{"session_id":sid,"line":"/ask-plan"}}),
            )
            .await;
            let sel_req2 = loop {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr2)).await.unwrap();
                if m["method"] == "ui.select" {
                    break m;
                }
            };

            let (task3, mut cr3, mut cw3) = spawn_web_conn(&rpc);
            rpc_send(
                &mut cw3,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr3, 1).await["error"].is_null());
            rpc_send(
                &mut cw3,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            let attach3 = read_reply(&mut cr3, 2).await;
            assert!(attach3["error"].is_null(), "{attach3}");

            let cancelled_sel_on_2 = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let m = rpc_read(&mut cr2).await;
                    if m["method"] == "$/cancel_request" && m["params"]["id"] == sel_req2["id"] {
                        break true;
                    }
                }
            })
            .await
            .expect("tab2 must receive $/cancel_request on handover");
            assert!(cancelled_sel_on_2);

            let sel_req3 = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let m = rpc_read(&mut cr3).await;
                    if m["method"] == "ui.select" {
                        break m;
                    }
                }
            })
            .await
            .expect("tab3 must receive transferred ui.select");
            rpc_send(
                &mut cw3,
                json!({"jsonrpc":"2.0","id":sel_req3["id"],"result":{"index":0,"item_id":"approve"}}),
            )
            .await;
            let cmd_sel_res = read_reply(&mut cr_ctrl, 11).await;
            assert!(cmd_sel_res["error"].is_null(), "/ask-plan failed: {cmd_sel_res}");
            assert_eq!(cmd_sel_res["result"]["result"]["idx"], 1, "{cmd_sel_res}");
            assert_eq!(cmd_sel_res["result"]["result"]["item_id"], "approve", "{cmd_sel_res}");

            // 3. Explicit ui.detach fails closed immediately without parking.
            rpc_send(
                &mut cw_ctrl,
                json!({"jsonrpc":"2.0","id":12,"method":"commands.run","params":{"session_id":sid,"line":"/ask-q"}}),
            )
            .await;
            let _q_req3 = loop {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr3)).await.unwrap();
                if m["method"] == "ui.questions" {
                    break m;
                }
            };
            rpc_send(
                &mut cw3,
                json!({"jsonrpc":"2.0","id":3,"method":"ui.detach","params":{"session_id":sid}}),
            )
            .await;
            assert!(read_reply(&mut cr3, 3).await["error"].is_null());
            let detached_res = tokio::time::timeout(Duration::from_millis(500), read_reply(&mut cr_ctrl, 12))
                .await
                .expect("explicit ui.detach must fail closed immediately without waiting for reconnect grace");
            assert_eq!(detached_res["result"]["result"]["err"], "unavailable", "{detached_res}");

            // 4. Grace expiry after disconnect fails closed without hanging.
            rpc.set_approval_reconnect_grace(Duration::from_millis(80));
            let (task4, mut cr4, mut cw4) = spawn_web_conn(&rpc);
            rpc_send(
                &mut cw4,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}}),
            )
            .await;
            assert!(read_reply(&mut cr4, 1).await["error"].is_null());
            rpc_send(
                &mut cw4,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr4, 2).await["error"].is_null());
            rpc_send(
                &mut cw_ctrl,
                json!({"jsonrpc":"2.0","id":13,"method":"commands.run","params":{"session_id":sid,"line":"/ask-q"}}),
            )
            .await;
            let _ = loop {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr4)).await.unwrap();
                if m["method"] == "ui.questions" {
                    break m;
                }
            };
            drop((cw4, cr4));
            tokio::time::timeout(Duration::from_secs(2), task4).await.unwrap().unwrap();
            let expired_res = tokio::time::timeout(Duration::from_secs(1), read_reply(&mut cr_ctrl, 13))
                .await
                .expect("ui.questions must fail closed when grace expires");
            assert_eq!(expired_res["result"]["result"]["err"], "unavailable", "{expired_res}");

            drop((cw3, cr3));
            tokio::time::timeout(Duration::from_secs(2), task3).await.unwrap().unwrap();
            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(2), task2).await.unwrap().unwrap();
            drop((cw_ctrl, cr_ctrl));
            tokio::time::timeout(Duration::from_secs(2), task_ctrl).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

/// `#798`: `/profile` over Web/RPC must keep the overlay node within strict JSON resource limits
/// even when the process-global profile buffer accumulates >700 entries, and must never leak a
/// raw Lua `stack traceback:` in any error message.
#[tokio::test]
async fn profile_command_over_rpc_bounds_large_timeline_and_sanitizes_errors() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _hg, rpc, mut cr, mut cw, task, sid) = setup_rpc(true).await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr, 2).await["error"].is_null());

            for i in 0..750 {
                mare_shared::profile::mark(&format!("plugin fake-plugin-{i} (user)"));
            }

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"commands.run","params":{"session_id":sid,"line":"/profile"}}),
            )
            .await;
            let mut saw_overlay = false;
            let reply = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let m = rpc_read(&mut cr).await;
                    if m["method"] == "ui.overlay" && m["params"]["title"] == "Profile" {
                        saw_overlay = true;
                    }
                    if m.get("method").is_none() && m["id"] == 3 {
                        break m;
                    }
                }
            })
            .await
            .expect("/profile must complete cleanly");
            assert!(reply["error"].is_null(), "/profile must not exceed JSON resource limit: {reply}");
            assert!(saw_overlay, "expected Profile ui.overlay broadcast over RPC");

            // Also confirm any injected ui.overlay Lua failure surfaces cleanly without a stack traceback.
            let rt = rpc.manager.session(&sid).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    mare.ui.overlay = function()
                        error("synthetic overlay failure", 2)
                    end
                    "#,
                )
                .exec()
                .unwrap();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"commands.run","params":{"session_id":sid,"line":"/profile"}}),
            )
            .await;
            let err_reply = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let m = rpc_read(&mut cr).await;
                    if m["method"] == "ui.notify" && m["params"]["level"] == "error" {
                        let msg = m["params"]["message"].as_str().unwrap_or("");
                        assert!(!msg.contains("stack traceback:"), "ui.notify leaked Lua traceback: {msg}");
                        assert!(!msg.contains("runtime error:"), "ui.notify leaked raw runtime error: {msg}");
                    }
                    if m.get("method").is_none() && m["id"] == 4 {
                        break m;
                    }
                }
            })
            .await
            .expect("/profile injected failure reply");
            let err_msg = err_reply["error"]["message"].as_str().unwrap_or("");
            assert!(err_msg.contains("synthetic overlay failure"), "unexpected error reply: {err_reply}");
            assert!(!err_msg.contains("stack traceback:"), "RPC error leaked Lua traceback: {err_msg}");
            assert!(!err_msg.contains("runtime error:"), "RPC error leaked raw runtime error: {err_msg}");

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

/// `#797`: `status.get` and `status/changed` over RPC must report `working` (`compacting`) from
/// `compact/started` through `compact/completed` (and `compact/idle` on failure/cancel).
#[tokio::test]
async fn status_reports_working_compacting_during_manual_compact_and_returns_to_idle() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _hg, rpc, mut cr, mut cw, task, sid) = setup_rpc(false).await;
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{"session_id":sid,"include":["status/changed"]}}),
            )
            .await;
            assert!(read_reply(&mut cr, 2).await["error"].is_null());

            let rt = rpc.manager.session(&sid).unwrap();
            rt.host
                .lua()
                .load(r#"mare.bus.emit("compact/started", { manual = true })"#)
                .exec()
                .ok();
            // Emit directly via kernel event log / status service bus so `status.lua` receives it cleanly.
            rt.host.kernel.emit_json("compact/started", json!({ "reason": "manual" })).await;

            let started_ev = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let m = rpc_read(&mut cr).await;
                    if m["method"] == "event"
                        && m["params"]["type"] == "status/changed"
                        && m["params"]["data"]["state"] == "working"
                    {
                        break m;
                    }
                }
            })
            .await
            .expect("status/changed must emit state=working when compaction starts");
            assert_eq!(started_ev["params"]["data"]["message"], "compacting", "{started_ev}");

            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":3,"method":"status.get","params":{}})).await;
            let during = read_reply(&mut cr, 3).await;
            assert_eq!(during["result"]["state"], "working", "{during}");
            assert_eq!(during["result"]["message"], "compacting", "{during}");

            rt.host.kernel.emit_json("compact/completed", json!({ "status": "compacted" })).await;
            let done_ev = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let m = rpc_read(&mut cr).await;
                    if m["method"] == "event"
                        && m["params"]["type"] == "status/changed"
                        && m["params"]["data"]["state"] == "idle"
                    {
                        break m;
                    }
                }
            })
            .await
            .expect("status/changed must return to idle on compact/completed");
            assert_eq!(done_ev["params"]["data"]["message"], "", "{done_ev}");

            // Cancellation/failure releasing via compact/idle must also restore idle cleanly.
            rt.host.kernel.emit_json("compact/started", json!({ "reason": "manual" })).await;
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":4,"method":"status.get","params":{}})).await;
            assert_eq!(read_reply(&mut cr, 4).await["result"]["state"], "working");

            rt.host.kernel.emit_json("compact/idle", json!({})).await;
            rpc_send(&mut cw, json!({"jsonrpc":"2.0","id":5,"method":"status.get","params":{}})).await;
            let after_idle = read_reply(&mut cr, 5).await;
            assert_eq!(after_idle["result"]["state"], "idle", "{after_idle}");

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn select_handle_update_before_live_handover_delivers_updated_items_to_second_tab() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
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
            rpc.set_approval_reconnect_grace(Duration::from_secs(3));

            let cmds = rt.host.service_table("commands").unwrap();
            rt.host.lua().globals().set("TEST_CMDS", cmds).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    TEST_CMDS:register("ask-updated", {
                        run = function()
                            local idx, _, key, _, item_id = mare.ui.select({
                                title = "Pick item",
                                items = {
                                    { item_id = "old-1", label = "Old One" },
                                    { item_id = "old-2", label = "Old Two" },
                                },
                                on_open = function(sel)
                                    _G.TEST_SEL_HANDLE = sel
                                end,
                            })
                            return { idx = idx, key = key, item_id = item_id }
                        end,
                    })
                    "#,
                )
                .exec()
                .unwrap();

            let spawn_conn = |rpc: &Rc<RpcRuntime>, owns_lifecycle: bool| {
                let (client, server) = tokio::io::duplex(131072);
                let (sr, sw) = tokio::io::split(server);
                let task = tokio::task::spawn_local(super::serve::serve_inner(
                    rpc.clone(),
                    sr,
                    sw,
                    Principal::Owner,
                    owns_lifecycle,
                    None,
                    std::future::pending(),
                ));
                let (cr, cw) = tokio::io::split(client);
                (task, BufReader::new(cr), cw)
            };

            let (task_ctrl, mut cr_ctrl, mut cw_ctrl) = spawn_conn(&rpc, true);
            rpc_send(
                &mut cw_ctrl,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr_ctrl, 1).await["error"].is_null());

            let (task1, mut cr1, mut cw1) = spawn_conn(&rpc, false);
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 1).await["error"].is_null());
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 2).await["error"].is_null());

            rpc_send(
                &mut cw_ctrl,
                json!({"jsonrpc":"2.0","id":10,"method":"commands.run","params":{"session_id":sid,"line":"/ask-updated"}}),
            )
            .await;
            let sel_req1 = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let m = rpc_read(&mut cr1).await;
                    if m["method"] == "ui.select" {
                        break m;
                    }
                }
            })
            .await
            .expect("tab1 must receive initial ui.select");
            assert_eq!(sel_req1["params"]["items"][0]["item_id"], "old-1");

            // Update items via handle:update(...) while Tab 1 holds the select, then verify live update.
            let updated: bool = rt
                .host
                .lua()
                .load(
                    r#"return _G.TEST_SEL_HANDLE:update({
                        items = {
                            { item_id = "new-1", label = "New One" },
                            { item_id = "new-2", label = "New Two" },
                        }
                    })"#,
                )
                .eval()
                .unwrap();
            assert!(updated, "handle:update must return true while open");
            let upd_note = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let m = rpc_read(&mut cr1).await;
                    if m["method"] == "ui/select-updated" {
                        break m;
                    }
                }
            })
            .await
            .expect("tab1 must receive ui/select-updated");
            assert_eq!(upd_note["params"]["items"][1]["item_id"], "new-2");

            // Hand over live to Tab 2: Tab 2 must receive the updated items, not the stale original items.
            let (task2, mut cr2, mut cw2) = spawn_conn(&rpc, false);
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 1).await["error"].is_null());
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 2).await["error"].is_null());

            let sel_req2 = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let m = rpc_read(&mut cr2).await;
                    if m["method"] == "ui.select" {
                        break m;
                    }
                }
            })
            .await
            .expect("tab2 must receive transferred ui.select");
            assert_eq!(sel_req2["params"]["items"].as_array().unwrap().len(), 2, "{sel_req2}");
            assert_eq!(sel_req2["params"]["items"][0]["item_id"], "new-1", "{sel_req2}");
            assert_eq!(sel_req2["params"]["items"][1]["item_id"], "new-2", "{sel_req2}");

            // Also verify handle:update while parked (after Tab 2 disconnects transiently, before Tab 3 attaches).
            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(2), task2).await.unwrap().unwrap();
            let parked_upd: bool = rt
                .host
                .lua()
                .load(
                    r#"return _G.TEST_SEL_HANDLE:update({
                        items = {
                            { item_id = "parked-1", label = "Parked One" },
                            { item_id = "parked-2", label = "Parked Two" },
                        }
                    })"#,
                )
                .eval()
                .unwrap();
            assert!(parked_upd, "handle:update while parked must succeed");

            let (task3, mut cr3, mut cw3) = spawn_conn(&rpc, false);
            rpc_send(
                &mut cw3,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr3, 1).await["error"].is_null());
            rpc_send(
                &mut cw3,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr3, 2).await["error"].is_null());
            let sel_req3 = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let m = rpc_read(&mut cr3).await;
                    if m["method"] == "ui.select" {
                        break m;
                    }
                }
            })
            .await
            .expect("tab3 must receive re-offered ui.select with parked update");
            assert_eq!(sel_req3["params"]["items"][0]["item_id"], "parked-1", "{sel_req3}");
            assert_eq!(sel_req3["params"]["items"][1]["item_id"], "parked-2", "{sel_req3}");

            rpc_send(
                &mut cw3,
                json!({"jsonrpc":"2.0","id":sel_req3["id"],"result":{"index":1,"item_id":"parked-2"}}),
            )
            .await;
            let cmd_res = tokio::time::timeout(Duration::from_secs(2), read_reply(&mut cr_ctrl, 10)).await.unwrap();
            assert!(cmd_res["error"].is_null(), "{cmd_res}");
            assert_eq!(cmd_res["result"]["result"]["idx"], 2, "{cmd_res}");
            assert_eq!(cmd_res["result"]["result"]["item_id"], "parked-2", "{cmd_res}");

            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(2), task1).await.unwrap().unwrap();
            drop((cw3, cr3));
            tokio::time::timeout(Duration::from_secs(2), task3).await.unwrap().unwrap();
            drop((cw_ctrl, cr_ctrl));
            tokio::time::timeout(Duration::from_secs(2), task_ctrl).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn select_handle_close_wakes_parked_select_immediately() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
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
            rpc.set_approval_reconnect_grace(Duration::from_secs(5));

            let cmds = rt.host.service_table("commands").unwrap();
            rt.host.lua().globals().set("TEST_CMDS", cmds).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    TEST_CMDS:register("ask-park-close", {
                        run = function()
                            local idx, reason = mare.ui.select({
                                title = "Parked close",
                                items = { "One", "Two" },
                                on_open = function(sel)
                                    _G.PARKED_SEL_HANDLE = sel
                                end,
                            })
                            return { idx = idx, reason = reason }
                        end,
                    })
                    "#,
                )
                .exec()
                .unwrap();

            let (c_ctrl, s_ctrl) = tokio::io::duplex(131072);
            let (sr_ctrl, sw_ctrl) = tokio::io::split(s_ctrl);
            let task_ctrl = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr_ctrl,
                sw_ctrl,
                Principal::Owner,
                true,
                None,
                std::future::pending(),
            ));
            let (cr_ctrl, mut cw_ctrl) = tokio::io::split(c_ctrl);
            let mut cr_ctrl = BufReader::new(cr_ctrl);
            rpc_send(
                &mut cw_ctrl,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr_ctrl, 1).await["error"].is_null());

            let (c1, s1) = tokio::io::duplex(131072);
            let (sr1, sw1) = tokio::io::split(s1);
            let task1 = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr1,
                sw1,
                Principal::Owner,
                false,
                None,
                std::future::pending(),
            ));
            let (cr1, mut cw1) = tokio::io::split(c1);
            let mut cr1 = BufReader::new(cr1);
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 1).await["error"].is_null());
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 2).await["error"].is_null());

            rpc_send(
                &mut cw_ctrl,
                json!({"jsonrpc":"2.0","id":10,"method":"commands.run","params":{"session_id":sid,"line":"/ask-park-close"}}),
            )
            .await;
            let _sel_req = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let m = rpc_read(&mut cr1).await;
                    if m["method"] == "ui.select" {
                        break m;
                    }
                }
            })
            .await
            .expect("tab1 must receive ui.select");

            // Drop Tab 1 so select parks waiting for reconnect grace (5s).
            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(2), task1).await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;

            // Calling handle:close() while parked must resolve immediately with reason="cancelled".
            let started = std::time::Instant::now();
            let closed: bool = rt.host.lua().load("return _G.PARKED_SEL_HANDLE:close()").eval().unwrap();
            assert!(closed, "handle:close() must return true");

            let cmd_res = tokio::time::timeout(Duration::from_secs(2), read_reply(&mut cr_ctrl, 10))
                .await
                .expect("parked ui.select must wake immediately on handle:close() instead of waiting for grace expiry");
            assert!(started.elapsed() < Duration::from_secs(2), "elapsed {:?}", started.elapsed());
            assert!(cmd_res["error"].is_null(), "{cmd_res}");
            assert!(cmd_res["result"]["result"]["idx"].is_null(), "{cmd_res}");
            assert_eq!(cmd_res["result"]["result"]["reason"], "cancelled", "{cmd_res}");

            drop((cw_ctrl, cr_ctrl));
            tokio::time::timeout(Duration::from_secs(2), task_ctrl).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn ui_attach_viewport_await_race_returns_responder_false_and_emits_revocation_notice() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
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

            // Pause `ui/resize` inside `apply_viewport` so Tab 2 can supersede Tab 1 mid-await.
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let entered_cell = std::rc::Rc::new(std::cell::RefCell::new(Some(entered_tx)));
            let release_cell = std::rc::Rc::new(std::cell::RefCell::new(Some(release_rx)));
            let hold_fn = mare_shared::lua::reg::test_async_fn(rt.host.lua(), move |_, _ev: mlua::Value| {
                let entered = entered_cell.borrow_mut().take();
                let release = release_cell.borrow_mut().take();
                async move {
                    if let Some(tx) = entered {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release {
                        let _ = rx.await;
                    }
                    Ok(true)
                }
            })
            .unwrap();
            rt.host.lua().load("local f = ...; mare.on('ui/resize', f)").call::<()>(hold_fn).unwrap();

            let spawn_tab = |rpc: &Rc<RpcRuntime>| {
                let (client, server) = tokio::io::duplex(131072);
                let (sr, sw) = tokio::io::split(server);
                let task = tokio::task::spawn_local(super::serve::serve_inner(
                    rpc.clone(),
                    sr,
                    sw,
                    Principal::Owner,
                    false,
                    None,
                    std::future::pending(),
                ));
                let (cr, cw) = tokio::io::split(client);
                (task, BufReader::new(cr), cw)
            };

            let (task1, mut cr1, mut cw1) = spawn_tab(&rpc);
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 1).await["error"].is_null());

            // Tab 1 starts ui.attach(responder=true, viewport=...) and pauses inside apply_viewport.
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true,"viewport":{"width":111,"height":33}}}),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(2), entered_rx).await.unwrap().unwrap();

            // While Tab 1 is awaiting ui/resize, Tab 2 claims responder via ui.attach(responder=true).
            let (task2, mut cr2, mut cw2) = spawn_tab(&rpc);
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 1).await["error"].is_null());
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            let attach2 = read_reply(&mut cr2, 2).await;
            assert!(attach2["error"].is_null(), "{attach2}");
            assert_eq!(attach2["result"]["responder"], true, "{attach2}");

            // Unblock Tab 1's apply_viewport. Tab 1 must observe revocation notice AND responder=false in its reply.
            let _ = release_tx.send(());
            let mut saw_revoked_note = false;
            let attach1 = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let m = rpc_read(&mut cr1).await;
                    if m["method"] == "ui.responder_changed" {
                        assert_eq!(m["params"]["session_id"], sid, "{m}");
                        assert_eq!(m["params"]["responder"], false, "{m}");
                        saw_revoked_note = true;
                    }
                    if m.get("method").is_none() && m["id"] == 2 {
                        break m;
                    }
                }
            })
            .await
            .expect("tab1 must receive ui.attach reply");
            assert!(saw_revoked_note, "tab1 must receive ui.responder_changed(responder=false)");
            assert!(attach1["error"].is_null(), "{attach1}");
            assert_eq!(
                attach1["result"]["responder"], false,
                "superseded tab1 must receive responder=false instead of stale wants_responder: {attach1}"
            );

            // Tab 2 still owns responder and receives ui.responder_changed when Tab 3 takes over.
            let (task3, mut cr3, mut cw3) = spawn_tab(&rpc);
            rpc_send(
                &mut cw3,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr3, 1).await["error"].is_null());
            rpc_send(
                &mut cw3,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            let attach3 = read_reply(&mut cr3, 2).await;
            assert_eq!(attach3["result"]["responder"], true, "{attach3}");

            let tab2_revoked = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let m = rpc_read(&mut cr2).await;
                    if m["method"] == "ui.responder_changed" {
                        break m;
                    }
                }
            })
            .await
            .expect("tab2 must receive ui.responder_changed when superseded by tab3");
            assert_eq!(tab2_revoked["params"]["session_id"], sid, "{tab2_revoked}");
            assert_eq!(tab2_revoked["params"]["responder"], false, "{tab2_revoked}");

            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(2), task1).await.unwrap().unwrap();
            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(2), task2).await.unwrap().unwrap();
            drop((cw3, cr3));
            tokio::time::timeout(Duration::from_secs(2), task3).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn ui_attach_flush_events_await_revocation_returns_responder_false() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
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

            let spawn_tab = |rpc: &Rc<RpcRuntime>| {
                let (client, server) = tokio::io::duplex(131072);
                let (sr, sw) = tokio::io::split(server);
                let task = tokio::task::spawn_local(super::serve::serve_inner(
                    rpc.clone(),
                    sr,
                    sw,
                    Principal::Owner,
                    false,
                    None,
                    std::future::pending(),
                ));
                let (cr, cw) = tokio::io::split(client);
                (task, BufReader::new(cr), cw)
            };

            let (task1, mut cr1, mut cw1) = spawn_tab(&rpc);
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 1).await["error"].is_null());

            let conn1 = rpc
                .connections
                .borrow()
                .values()
                .next()
                .and_then(|w| w.upgrade())
                .expect("tab1 Conn");
            let entered = Rc::new(tokio::sync::Notify::new());
            let release = Rc::new(tokio::sync::Notify::new());
            *conn1.test_flush_barrier.borrow_mut() = Some((entered.clone(), release.clone()));

            // Tab 1 completes handle_ui_attach (snapshot responder=true) and pauses inside flush_events().await.
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(2), entered.notified())
                .await
                .expect("tab1 ui.attach must enter flush_events barrier");
            *conn1.test_flush_barrier.borrow_mut() = None;

            // While Tab 1 is inside flush_events().await, Tab 2 takes over answerer via ui.attach(responder=true).
            let (task2, mut cr2, mut cw2) = spawn_tab(&rpc);
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 1).await["error"].is_null());
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            let attach2 = read_reply(&mut cr2, 2).await;
            assert!(attach2["error"].is_null(), "{attach2}");
            assert_eq!(attach2["result"]["responder"], true, "{attach2}");

            // Unblock Tab 1's flush_events().await: Tab 1 must see ui.responder_changed(false)
            // followed by its ui.attach reply with responder=false (never true).
            release.notify_one();
            let mut saw_revoked_note = false;
            let attach1 = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let m = rpc_read(&mut cr1).await;
                    if m["method"] == "ui.responder_changed" {
                        assert_eq!(m["params"]["session_id"], sid, "{m}");
                        assert_eq!(m["params"]["responder"], false, "{m}");
                        saw_revoked_note = true;
                    }
                    if m.get("method").is_none() && m["id"] == 2 {
                        break m;
                    }
                }
            })
            .await
            .expect("tab1 must receive ui.attach reply");
            assert!(saw_revoked_note, "tab1 must receive ui.responder_changed(responder=false)");
            assert!(attach1["error"].is_null(), "{attach1}");
            assert_eq!(
                attach1["result"]["responder"], false,
                "post-flush ui.attach reply must recompute responder=false after takeover: {attach1}"
            );
            assert_eq!(
                conn1.answerer_activation_inflight.get(),
                0,
                "stale ResumeAnswerer hold must be disarmed when responder becomes false"
            );

            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(2), task1).await.unwrap().unwrap();
            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(2), task2).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn revoked_ui_attach_wakes_parked_request_on_sibling_session_immediately() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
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
            let rt_a = manager.create_session(opts.clone()).await.unwrap();
            let rt_b = manager.create_session(opts.clone()).await.unwrap();
            let sid_a = rt_a.session_id.clone();
            let sid_b = rt_b.session_id.clone();
            let rpc = RpcRuntime::new(manager, opts, rt_a.host.clone(), Some(sid_a.clone()), false);
            rpc.set_approval_reconnect_grace(Duration::from_secs(5));

            let cmds_b = rt_b.host.service_table("commands").unwrap();
            rt_b.host.lua().globals().set("TEST_CMDS", cmds_b).unwrap();
            rt_b.host
                .lua()
                .load(
                    r#"
                    TEST_CMDS:register("ask-b", {
                        run = function()
                            local idx, reason = mare.ui.select({
                                title = "Sibling select",
                                items = { "One", "Two" },
                            })
                            return { idx = idx, reason = reason }
                        end,
                    })
                    "#,
                )
                .exec()
                .unwrap();

            let spawn_tab = |rpc: &Rc<RpcRuntime>, owner: bool| {
                let (client, server) = tokio::io::duplex(131072);
                let (sr, sw) = tokio::io::split(server);
                let task = tokio::task::spawn_local(super::serve::serve_inner(
                    rpc.clone(),
                    sr,
                    sw,
                    Principal::Owner,
                    owner,
                    None,
                    std::future::pending(),
                ));
                let (cr, cw) = tokio::io::split(client);
                (task, BufReader::new(cr), cw)
            };

            // Control connection triggers `/ask-b` on session B.
            let (task_ctrl, mut cr_ctrl, mut cw_ctrl) = spawn_tab(&rpc, true);
            rpc_send(
                &mut cw_ctrl,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr_ctrl, 1).await["error"].is_null());
            let ctrl_id = rpc
                .connections
                .borrow()
                .values()
                .find_map(|w| w.upgrade().map(|c| c.id))
                .expect("ctrl_id");

            // Temporary UI responder on session B so `/ask-b` parks when it drops.
            let (task_tmp, mut cr_tmp, mut cw_tmp) = spawn_tab(&rpc, false);
            rpc_send(
                &mut cw_tmp,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}}),
            )
            .await;
            assert!(read_reply(&mut cr_tmp, 1).await["error"].is_null());
            rpc_send(
                &mut cw_tmp,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid_b,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr_tmp, 2).await["error"].is_null());

            rpc_send(
                &mut cw_ctrl,
                json!({"jsonrpc":"2.0","id":10,"method":"commands.run","params":{"session_id":sid_b,"line":"/ask-b"}}),
            )
            .await;
            let _tmp_sel = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let m = rpc_read(&mut cr_tmp).await;
                    if m["method"] == "ui.select" {
                        break m;
                    }
                }
            })
            .await
            .expect("tmp tab must receive ui.select on session B");

            // Drop tmp tab so session B's ui.select parks waiting for a new answerer (5s grace).
            drop((cw_tmp, cr_tmp));
            tokio::time::timeout(Duration::from_secs(2), task_tmp).await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;

            // Conn 1 initializes (without auto-attaching), starts ui.attach(A), and pauses inside flush_events().await.
            let (task1, mut cr1, mut cw1) = spawn_tab(&rpc, false);
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr1, 1).await["error"].is_null());

            let conn1 = rpc
                .connections
                .borrow()
                .values()
                .find_map(|w| w.upgrade().filter(|c| c.id != ctrl_id))
                .expect("conn1");
            let entered = Rc::new(tokio::sync::Notify::new());
            let release = Rc::new(tokio::sync::Notify::new());
            *conn1.test_flush_barrier.borrow_mut() = Some((entered.clone(), release.clone()));

            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid_a,"responder":true}}),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(2), entered.notified())
                .await
                .expect("conn1 ui.attach(A) must enter flush_events barrier");
            *conn1.test_flush_barrier.borrow_mut() = None;
            assert_eq!(conn1.answerer_activation_inflight.get(), 1);

            // While ui.attach(A) holds answerer_activation_inflight, conn1 attaches session B.
            // B's activation completes, decrements inflight 2 -> 1, and leaves B's parked wait deferred.
            rpc_send(
                &mut cw1,
                json!({"jsonrpc":"2.0","id":3,"method":"ui.attach","params":{"session_id":sid_b,"responder":true}}),
            )
            .await;
            let attach_b1 = read_reply(&mut cr1, 3).await;
            assert!(attach_b1["error"].is_null(), "{attach_b1}");
            assert_eq!(attach_b1["result"]["responder"], true, "{attach_b1}");
            assert_eq!(conn1.answerer_activation_inflight.get(), 1);

            // Conn 2 takes over session A while conn1's ui.attach(A) is still inside flush_events().await.
            let (task2, mut cr2, mut cw2) = spawn_tab(&rpc, false);
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr2, 1).await["error"].is_null());
            rpc_send(
                &mut cw2,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid_a,"responder":true}}),
            )
            .await;
            let attach_a2 = read_reply(&mut cr2, 2).await;
            assert!(attach_a2["error"].is_null(), "{attach_a2}");
            assert_eq!(attach_a2["result"]["responder"], true, "{attach_a2}");

            // Unblock conn1's ui.attach(A): it must return responder=false, drop the final hold,
            // and immediately wake session B's parked ui.select on conn1 (well under the 5s grace).
            let unblocked_at = std::time::Instant::now();
            release.notify_one();

            let mut attach_a1 = None;
            let mut sel_b = None;
            tokio::time::timeout(Duration::from_secs(2), async {
                while attach_a1.is_none() || sel_b.is_none() {
                    let m = rpc_read(&mut cr1).await;
                    if m.get("method").is_none() && m["id"] == 2 {
                        attach_a1 = Some(m);
                    } else if m["method"] == "ui.select" && m["params"]["session_id"] == sid_b {
                        sel_b = Some(m);
                    }
                }
            })
            .await
            .expect("revoking ui.attach(A) must immediately wake parked ui.select on sibling session B");
            assert!(unblocked_at.elapsed() < Duration::from_secs(2), "elapsed {:?}", unblocked_at.elapsed());

            let attach_a1 = attach_a1.unwrap();
            assert!(attach_a1["error"].is_null(), "{attach_a1}");
            assert_eq!(attach_a1["result"]["responder"], false, "{attach_a1}");
            assert_eq!(conn1.answerer_activation_inflight.get(), 0);

            let sel_b = sel_b.unwrap();
            rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":sel_b["id"],"result":{"index":1}})).await;
            let cmd_res = tokio::time::timeout(Duration::from_secs(2), read_reply(&mut cr_ctrl, 10))
                .await
                .expect("commands.run(/ask-b) must finish after conn1 answers woken ui.select");
            assert!(cmd_res["error"].is_null(), "{cmd_res}");
            assert_eq!(cmd_res["result"]["result"]["idx"], 2, "{cmd_res}");

            drop((cw1, cr1, cw2, cr2, cw_ctrl, cr_ctrl));
            tokio::time::timeout(Duration::from_secs(2), task1).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(2), task2).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(2), task_ctrl).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn tasks_cancel_confirm_dialog_shows_task_name_aligns_buttons_and_auto_dismisses_on_finish() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&sid).unwrap();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr, 2).await["error"].is_null());
            *rt.host.ui.transcript_view_id.write().unwrap() = Some("task:t-dlg".to_string());

            // Register a cancellable task and invoke `tasks.cancel` on the open view, keeping `ui.select` open.
            let tasks_svc = rt.host.service_table("tasks").expect("tasks service required");
            rt.host.lua().globals().set("TEST_TASKS", tasks_svc).unwrap();
            let cancel_fut = {
                let host = rt.host.clone();
                tokio::task::spawn_local(async move {
                    host.lua()
                        .load(
                            r#"
                            TEST_TASKS:register({
                                task_id = "t-dlg",
                                kind = "workflow",
                                label = "deploy-check",
                                callbacks = { cancel = function() end },
                            })
                            assert(TEST_TASKS:open_task("t-dlg"), "open_task must open task view")
                            return mare.keymap.invoke("tasks.cancel", { context = "transcript" }) == true
                            "#,
                        )
                        .eval_async::<bool>()
                        .await
                })
            };

            let mut cancel_fut = std::pin::pin!(cancel_fut);
            let mut seen = Vec::new();
            let req = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    tokio::select! {
                        res = &mut cancel_fut => {
                            panic!("cancel_fut ended before opening confirm dialog: {res:?}; seen RPC messages: {seen:?}");
                        }
                        m = rpc_read(&mut cr) => {
                            if m["method"] == "ui.select" {
                                break m;
                            }
                            seen.push(m);
                        }
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("tasks:cancel must open confirm dialog via ui.select; seen RPC messages: {seen:?}"));
            assert_eq!(req["params"]["kind"], "confirm", "{req}");
            let title = req["params"]["title"].as_str().unwrap_or("");
            assert!(title.contains("Cancel task?"), "confirm title must keep Cancel task?: {req}");
            assert!(title.contains("deploy-check"), "confirm title must include task name: {req}");
            assert_eq!(req["params"]["items"][0]["label"], "Yes", "{req}");
            assert_eq!(req["params"]["items"][1]["label"], "No", "{req}");

            // Finish the task while the confirm dialog is open: dialog MUST auto-dismiss automatically.
            rt.host.lua().load(r#"TEST_TASKS:finish("t-dlg", "completed")"#).exec().unwrap();

            let cancelled_note = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let m = rpc_read(&mut cr).await;
                    if m["method"] == "$/cancel_request" && m["params"]["id"] == req["id"] {
                        break m;
                    }
                }
            })
            .await
            .expect("finishing task must automatically cancel open confirm dialog");
            assert_eq!(cancelled_note["params"]["id"], req["id"]);
            assert!(cancel_fut.await.unwrap().unwrap());

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn ui_call_keymap_interrupt_emits_key_interrupt_handlers_before_abort_fallback() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&sid).unwrap();
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}}),
            )
            .await;
            assert!(read_reply(&mut cr, 2).await["error"].is_null());

            // Register a ui:handler("interrupt") that consumes the interrupt when an overlay/panel is active,
            // plus an editor-empty check matching idle Esc forwarding from RPC clients.
            let ui_tbl = rt.host.service_table("ui").unwrap();
            rt.host.lua().globals().set("TEST_UI_INTERRUPT", ui_tbl).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    TEST_INTERRUPT_CALLS = 0
                    TEST_HANDLE_NEXT = true
                    TEST_LAST_EMPTY = nil
                    TEST_UI_INTERRUPT:handler("interrupt", "rpc_keymap_interrupt_test", { order = 1 }, function(ev)
                        TEST_INTERRUPT_CALLS = TEST_INTERRUPT_CALLS + 1
                        if type(ev) == "table" then
                            TEST_LAST_EMPTY = ev.editor_empty
                        else
                            TEST_LAST_EMPTY = nil
                        end
                        if TEST_HANDLE_NEXT then
                            TEST_HANDLE_NEXT = false
                            return true
                        end
                        return false
                    end)
                    "#,
                )
                .exec()
                .expect("interrupt handler registration must succeed");

            // Empty editor -> ev.editor_empty == true and handler consumes interrupt.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":3,"method":"ui.call_keymap","params":{"session_id":sid,"action":"interrupt"}}),
            )
            .await;
            let first = read_reply(&mut cr, 3).await;
            assert!(first["error"].is_null(), "{first}");
            assert_eq!(first["result"]["handled"], true, "{first}");

            let (calls1, empty1): (i64, bool) = rt
                .host
                .lua()
                .load("return TEST_INTERRUPT_CALLS, TEST_LAST_EMPTY == true")
                .eval()
                .unwrap();
            assert_eq!(calls1, 1);
            assert!(empty1, "idle RPC editor state must report editor_empty == true");

            // Non-empty editor -> ev.editor_empty == false and handler declines so core abort path stays reachable.
            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":4,"method":"ui.update_editor","params":{"session_id":sid,"text":"draft text"}}),
            )
            .await;
            assert!(read_reply(&mut cr, 4).await["error"].is_null());

            rpc_send(
                &mut cw,
                json!({"jsonrpc":"2.0","id":5,"method":"ui.call_keymap","params":{"session_id":sid,"action":"interrupt"}}),
            )
            .await;
            let second = read_reply(&mut cr, 5).await;
            assert!(second["error"].is_null(), "{second}");
            assert_eq!(second["result"]["handled"], true, "{second}");

            let (calls2, empty2): (i64, bool) = rt
                .host
                .lua()
                .load("return TEST_INTERRUPT_CALLS, TEST_LAST_EMPTY == false")
                .eval()
                .unwrap();
            assert_eq!(calls2, 2);
            assert!(empty2, "draft text in RPC editor must report editor_empty == false");

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

/// `#939`: `mare.ui.notify(msg, level, opts)` forwards optional non-empty string `opts.id` as
/// `params.id` on RPC `ui.notify`, omitting `id` when absent, empty, or invalid.
#[tokio::test]
async fn ui_notify_forwards_non_empty_id_and_omits_absent_empty_or_invalid() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _hg, rpc, mut cr, cw, task, sid) = setup_rpc(true).await;
            let rt = rpc.manager.session(&sid).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    mare.ui.notify("with-id", "info", { id = "progress-1" })
                    mare.ui.notify("no-opts", "info")
                    mare.ui.notify("empty-id", "warning", { id = "" })
                    mare.ui.notify("num-id", "info", { id = 42 })
                    mare.ui.notify("bad-opts", "error", "not-a-table")
                    "#,
                )
                .exec()
                .unwrap();

            let mut received = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), async {
                while received.len() < 5 {
                    let m = rpc_read(&mut cr).await;
                    if m["method"] == "ui.notify" {
                        received.push(m["params"].clone());
                    }
                }
            })
            .await
            .expect("expected 5 ui.notify notifications");

            assert_eq!(received[0]["text"], "with-id");
            assert_eq!(received[0]["id"], "progress-1");
            for (idx, exp_text) in [(1, "no-opts"), (2, "empty-id"), (3, "num-id"), (4, "bad-opts")] {
                assert_eq!(received[idx]["text"], exp_text);
                assert!(received[idx].get("id").is_none(), "expected id omitted for {exp_text}: {}", received[idx]);
            }

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn ui_confirm_and_input_park_across_disconnect_and_reoffer_on_reattach() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let _home_guard = EnvGuard::set("MARE_HOME", home.path());
            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "onboarding": { "plugins": false }, "permissions": { "enabled": false } }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let sid = rt.session_id.clone();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(sid.clone()), false);
            rpc.set_approval_reconnect_grace(Duration::from_secs(3));

            let cmds = rt.host.service_table("commands").unwrap();
            rt.host.lua().globals().set("TEST_CMDS_RESILIENT", cmds).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    TEST_CMDS_RESILIENT:register("ask-confirm", {
                        run = function()
                            local ok, err = mare.ui.confirm("Proceed?")
                            return { ok = ok, err = err }
                        end,
                    })
                    TEST_CMDS_RESILIENT:register("ask-input", {
                        run = function()
                            local text, err = mare.ui.input({ title = "Reason?" })
                            return { text = text, err = err }
                        end,
                    })
                    "#,
                )
                .exec()
                .unwrap();

            let spawn_web = |rpc: &Rc<RpcRuntime>| {
                let (client, server) = tokio::io::duplex(131072);
                let (sr, sw) = tokio::io::split(server);
                let task = tokio::task::spawn_local(super::serve::serve_inner(
                    rpc.clone(),
                    sr,
                    sw,
                    Principal::Owner,
                    false,
                    None,
                    std::future::pending(),
                ));
                let (cr, cw) = tokio::io::split(client);
                (task, BufReader::new(cr), cw)
            };

            let (c_ctrl, s_ctrl) = tokio::io::duplex(131072);
            let (sr_ctrl, sw_ctrl) = tokio::io::split(s_ctrl);
            let task_ctrl = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr_ctrl,
                sw_ctrl,
                Principal::Owner,
                true,
                None,
                std::future::pending(),
            ));
            let (cr_ctrl, mut cw_ctrl) = tokio::io::split(c_ctrl);
            let mut cr_ctrl = BufReader::new(cr_ctrl);
            rpc_send(
                &mut cw_ctrl,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr_ctrl, 1).await["error"].is_null());

            // 1. ui.confirm survives disconnect & re-offers to reattached tab.
            let (t1, mut cr1, mut cw1) = spawn_web(&rpc);
            rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}})).await;
            assert!(read_reply(&mut cr1, 1).await["error"].is_null());
            rpc_send(&mut cw1, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
            assert!(read_reply(&mut cr1, 2).await["error"].is_null());

            rpc_send(&mut cw_ctrl, json!({"jsonrpc":"2.0","id":10,"method":"commands.run","params":{"session_id":sid,"line":"/ask-confirm"}})).await;
            loop {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr1)).await.unwrap();
                if m["method"] == "ui.confirm" {
                    break;
                }
            }
            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(2), t1).await.unwrap().unwrap();

            let (t2, mut cr2, mut cw2) = spawn_web(&rpc);
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}})).await;
            assert!(read_reply(&mut cr2, 1).await["error"].is_null());
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
            let mut buffered = Vec::new();
            let attach2 = loop {
                let m = rpc_read(&mut cr2).await;
                if m["id"] == 2 {
                    break m;
                }
                buffered.push(m);
            };
            assert!(attach2["error"].is_null(), "{attach2}");

            let req2 = match buffered.into_iter().find(|m| m["method"] == "ui.confirm") {
                Some(m) => m,
                None => tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let m = rpc_read(&mut cr2).await;
                        if m["method"] == "ui.confirm" {
                            break m;
                        }
                    }
                })
                .await
                .expect("ui.confirm must re-offer after reconnect"),
            };
            rpc_send(&mut cw2, json!({"jsonrpc":"2.0","id":req2["id"],"result":{"confirmed":true}})).await;
            let confirm_res = read_reply(&mut cr_ctrl, 10).await;
            assert_eq!(confirm_res["result"]["result"]["ok"], true, "{confirm_res}");

            // 2. ui.input survives disconnect & re-offers to reattached tab (even when initialize has ui=false until ui.attach).
            rpc_send(&mut cw_ctrl, json!({"jsonrpc":"2.0","id":11,"method":"commands.run","params":{"session_id":sid,"line":"/ask-input"}})).await;
            loop {
                let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cr2)).await.unwrap();
                if m["method"] == "ui.input" {
                    break;
                }
            }
            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(2), t2).await.unwrap().unwrap();

            let (t3, mut cr3, mut cw3) = spawn_web(&rpc);
            rpc_send(&mut cw3, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}})).await;
            assert!(read_reply(&mut cr3, 1).await["error"].is_null());
            rpc_send(&mut cw3, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
            assert!(read_reply(&mut cr3, 2).await["error"].is_null());

            let in_req = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let m = rpc_read(&mut cr3).await;
                    if m["method"] == "ui.input" {
                        break m;
                    }
                }
            })
            .await
            .expect("ui.input must re-offer after reconnect");
            rpc_send(&mut cw3, json!({"jsonrpc":"2.0","id":in_req["id"],"result":{"text":"reattached-input"}})).await;
            let input_res = read_reply(&mut cr_ctrl, 11).await;
            assert_eq!(input_res["result"]["result"]["text"], "reattached-input", "{input_res}");

            drop((cw3, cr3, cw_ctrl, cr_ctrl));
            tokio::time::timeout(Duration::from_secs(2), t3).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(2), task_ctrl).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

/// `#834`: `ui.confirm`, `ui.input`, and `ui.editor` survive Web UI disconnect/reconnect, appear in
/// `events.subscribe` `retained.pending_interactions`, and complete the Lua command cleanly when
/// answered after reconnect (including releasing `external_editor_running` for `ui.editor`).
#[tokio::test]
async fn ui_confirm_input_editor_restored_in_pending_interactions_after_reconnect() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let _home_guard = EnvGuard::set("MARE_HOME", home.path());
            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "onboarding": { "plugins": false }, "permissions": { "enabled": false } }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let sid = rt.session_id.clone();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(sid.clone()), false);
            rpc.set_approval_reconnect_grace(Duration::from_secs(3));

            let cmds = rt.host.service_table("commands").unwrap();
            rt.host.lua().globals().set("TEST_CMDS_PENDING_INTERACTIONS", cmds).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    TEST_CMDS_PENDING_INTERACTIONS:register("pi-confirm", {
                        run = function()
                            local ok, err = mare.ui.confirm("Confirm reload?")
                            return { ok = ok, err = err }
                        end,
                    })
                    TEST_CMDS_PENDING_INTERACTIONS:register("pi-input", {
                        run = function()
                            local text, err = mare.ui.input({ title = "Input reload?" })
                            return { text = text, err = err }
                        end,
                    })
                    TEST_CMDS_PENDING_INTERACTIONS:register("pi-editor", {
                        run = function()
                            local text, err = mare.ui.editor({ title = "Edit reload?", prefill = "draft" })
                            return { text = text, err = err }
                        end,
                    })
                    "#,
                )
                .exec()
                .unwrap();

            let spawn_web = |rpc: &Rc<RpcRuntime>| {
                let (client, server) = tokio::io::duplex(131072);
                let (sr, sw) = tokio::io::split(server);
                let task = tokio::task::spawn_local(super::serve::serve_inner(
                    rpc.clone(),
                    sr,
                    sw,
                    Principal::Owner,
                    false,
                    None,
                    std::future::pending(),
                ));
                let (cr, cw) = tokio::io::split(client);
                (task, BufReader::new(cr), cw)
            };

            let (c_ctrl, s_ctrl) = tokio::io::duplex(131072);
            let (sr_ctrl, sw_ctrl) = tokio::io::split(s_ctrl);
            let task_ctrl = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr_ctrl,
                sw_ctrl,
                Principal::Owner,
                true,
                None,
                std::future::pending(),
            ));
            let (cr_ctrl, mut cw_ctrl) = tokio::io::split(c_ctrl);
            let mut cr_ctrl = BufReader::new(cr_ctrl);
            rpc_send(
                &mut cw_ctrl,
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}}),
            )
            .await;
            assert!(read_reply(&mut cr_ctrl, 1).await["error"].is_null());

            let (mut cur_task, mut cur_cr, mut cur_cw) = spawn_web(&rpc);
            rpc_send(&mut cur_cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}})).await;
            assert!(read_reply(&mut cur_cr, 1).await["error"].is_null());
            rpc_send(&mut cur_cw, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
            assert!(read_reply(&mut cur_cr, 2).await["error"].is_null());

            let mut cmd_id = 10u64;
            for (line, expected_method, reply_payload, result_field, expected_val) in [
                ("/pi-confirm", "ui.confirm", json!({"confirmed":true}), "ok", json!(true)),
                ("/pi-input", "ui.input", json!({"text":"after-reload-input"}), "text", json!("after-reload-input")),
                ("/pi-editor", "ui.editor", json!({"text":"after-reload-editor"}), "text", json!("after-reload-editor")),
            ] {
                cmd_id += 1;
                rpc_send(
                    &mut cw_ctrl,
                    json!({"jsonrpc":"2.0","id":cmd_id,"method":"commands.run","params":{"session_id":sid,"line":line}}),
                )
                .await;
                loop {
                    let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut cur_cr)).await.unwrap();
                    if m["method"] == expected_method {
                        break;
                    }
                }
                if expected_method == "ui.editor" {
                    assert!(rt.host.shell.is_external_editor_running());
                }

                // Simulate browser reload on active UI tab.
                drop((cur_cw, cur_cr));
                tokio::time::timeout(Duration::from_secs(2), cur_task).await.unwrap().unwrap();

                // Reconnect fresh tab: `initialize` -> `ui.attach` -> `events.subscribe` (baseline snapshot).
                let (next_task, mut next_cr, mut next_cw) = spawn_web(&rpc);
                rpc_send(&mut next_cw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}})).await;
                assert!(read_reply(&mut next_cr, 1).await["error"].is_null());
                rpc_send(&mut next_cw, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
                let mut buffered = Vec::new();
                let attach = loop {
                    let m = tokio::time::timeout(Duration::from_secs(2), rpc_read(&mut next_cr)).await.unwrap();
                    if m.get("method").is_none() && m["id"] == 2 {
                        break m;
                    }
                    buffered.push(m);
                };
                assert!(attach["error"].is_null(), "{attach}");
                if expected_method == "ui.editor" {
                    assert_eq!(
                        attach["result"]["snapshot"]["editor_state"]["external_editor_running"],
                        true,
                        "{attach}"
                    );
                }

                // Subscribe right after `ui.attach` and verify `pending_interactions` in baseline snapshot!
                rpc_send(&mut next_cw, json!({"jsonrpc":"2.0","id":3,"method":"events.subscribe","params":{"session_id":sid}})).await;
                let mut saw_prompt = buffered.iter().find(|m| m["method"] == expected_method).cloned();
                let mut saw_snap = buffered.iter().find(|m| m["method"] == methods::SNAPSHOT).cloned();
                let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                while saw_snap.is_none() || saw_prompt.is_none() {
                    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                    let m = tokio::time::timeout(rem, rpc_read(&mut next_cr))
                        .await
                        .unwrap_or_else(|_| panic!("timed out waiting for {expected_method} (prompt={saw_prompt:?}) and snapshot (snap={saw_snap:?})"));
                    if m["method"] == expected_method {
                        saw_prompt = Some(m);
                    } else if m["method"] == methods::SNAPSHOT {
                        saw_snap = Some(m);
                    }
                }
                let reoffered = saw_prompt.unwrap();
                let snap = saw_snap.unwrap();
                let pending = snap["params"]["retained"]["pending_interactions"]
                    .as_array()
                    .expect("baseline snapshot must include pending_interactions array");
                assert!(
                    pending.iter().any(|item| item["method"] == expected_method && item["id"] == reoffered["id"]),
                    "{expected_method} must appear in baseline retained.pending_interactions (snap={snap}, reoffered={reoffered})"
                );

                // Answer the re-offered prompt and verify the Lua command completes cleanly.
                rpc_send(&mut next_cw, json!({"jsonrpc":"2.0","id":reoffered["id"],"result":reply_payload})).await;
                let cmd_res = read_reply(&mut cr_ctrl, cmd_id).await;
                assert!(cmd_res["error"].is_null(), "{line} failed: {cmd_res}");
                assert_eq!(cmd_res["result"]["result"][result_field], expected_val, "{cmd_res}");
                if expected_method == "ui.editor" {
                    assert!(!rt.host.shell.is_external_editor_running(), "editor guard must clear after reply");
                }

                cur_task = next_task;
                cur_cr = next_cr;
                cur_cw = next_cw;
            }

            drop((cur_cw, cur_cr, cw_ctrl, cr_ctrl));
            tokio::time::timeout(Duration::from_secs(2), cur_task).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(2), task_ctrl).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn answerer_slot_hands_back_on_ui_detach_and_disconnect_to_eligible_owner() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let _home_guard = EnvGuard::set("MARE_HOME", home.path());
            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "onboarding": { "plugins": false }, "permissions": { "preset": "read-only" } }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let sid = rt.session_id.clone();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(sid.clone()), false);

            let spawn_conn = |rpc: &Rc<RpcRuntime>| {
                let (client, server) = tokio::io::duplex(131072);
                let (sr, sw) = tokio::io::split(server);
                let task = tokio::task::spawn_local(super::serve::serve_inner(
                    rpc.clone(),
                    sr,
                    sw,
                    Principal::Owner,
                    false,
                    None,
                    std::future::pending(),
                ));
                let (cr, cw) = tokio::io::split(client);
                (task, BufReader::new(cr), cw)
            };

            // 1. Raw RPC client connects with approvals=true, ui=false -> acquires AnswererSlot.
            let (t_raw, mut cr_raw, mut cw_raw) = spawn_conn(&rpc);
            rpc_send(&mut cw_raw, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false,"approvals":true}}})).await;
            assert!(read_reply(&mut cr_raw, 1).await["error"].is_null());
            let raw_holder = rt.host.answerer.holder().expect("raw approvals client should hold answerer");

            // 2. Web UI tab attaches with ui=true -> takes over AnswererSlot.
            let (t_tab1, mut cr_tab1, mut cw_tab1) = spawn_conn(&rpc);
            rpc_send(&mut cw_tab1, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true,"approvals":true}}})).await;
            assert!(read_reply(&mut cr_tab1, 1).await["error"].is_null());
            rpc_send(&mut cw_tab1, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
            let att1 = read_reply(&mut cr_tab1, 2).await;
            assert_eq!(att1["result"]["responder"], true, "{att1}");
            let tab1_holder = rt.host.answerer.holder().expect("tab1 holds answerer");
            assert_ne!(tab1_holder, raw_holder);

            // 3. Explicit ui.detach on tab1 hands AnswererSlot back to the eligible raw RPC client (tab1 still keeps approvals unless disconnected, so test ui-only tab detach!).
            rpc_send(&mut cw_tab1, json!({"jsonrpc":"2.0","id":3,"method":"connection.set_capabilities","params":{"capabilities":{"callbacks":false,"ui":true,"approvals":false,"elicitation":false}}})).await;
            let rep3 = read_reply(&mut cr_tab1, 3).await;
            assert!(rep3["error"].is_null(), "{rep3}");
            rpc_send(&mut cw_tab1, json!({"jsonrpc":"2.0","id":4,"method":"ui.detach","params":{"session_id":sid}})).await;
            assert!(read_reply(&mut cr_tab1, 4).await["error"].is_null());
            assert_eq!(
                rt.host.answerer.holder(),
                Some(raw_holder),
                "ui.detach on ui-only tab must hand AnswererSlot back to raw approvals client"
            );

            // 4. Two Web UI tabs: tab2 attaches taking over responder; closing tab2 hands UI responder back to tab1!
            // (tab1 answers approvals again, as a web tab does: an attached UI-only client ranks after
            // the raw approvals client.)
            rpc_send(&mut cw_tab1, json!({"jsonrpc":"2.0","id":6,"method":"connection.set_capabilities","params":{"capabilities":{"callbacks":false,"ui":true,"approvals":true,"elicitation":false}}})).await;
            assert!(read_reply(&mut cr_tab1, 6).await["error"].is_null());
            rpc_send(&mut cw_tab1, json!({"jsonrpc":"2.0","id":5,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
            assert_eq!(read_reply(&mut cr_tab1, 5).await["result"]["responder"], true);
            let (t_tab2, mut cr_tab2, mut cw_tab2) = spawn_conn(&rpc);
            rpc_send(&mut cw_tab2, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}})).await;
            assert!(read_reply(&mut cr_tab2, 1).await["error"].is_null());
            rpc_send(&mut cw_tab2, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
            assert_eq!(read_reply(&mut cr_tab2, 2).await["result"]["responder"], true);
            let tab2_holder = rt.host.answerer.holder().expect("tab2 holds answerer");
            assert!(!rt.host.shell.is_responder(tab1_holder));
            assert!(rt.host.shell.is_responder(tab2_holder));

            // Disconnect tab2: tab1 must regain responder and AnswererSlot.
            drop((cw_tab2, cr_tab2));
            tokio::time::timeout(Duration::from_secs(2), t_tab2).await.unwrap().unwrap();
            assert_eq!(rt.host.answerer.holder(), Some(tab1_holder), "disconnecting tab2 must hand AnswererSlot back to tab1");
            assert!(rt.host.shell.is_responder(tab1_holder), "disconnecting tab2 must restore tab1 UI responder");

            // Disconnect tab1: raw approvals client must regain AnswererSlot.
            drop((cw_tab1, cr_tab1));
            tokio::time::timeout(Duration::from_secs(2), t_tab1).await.unwrap().unwrap();
            assert_eq!(rt.host.answerer.holder(), Some(raw_holder), "disconnecting tab1 must hand AnswererSlot back to raw RPC client");

            drop((cw_raw, cr_raw));
            tokio::time::timeout(Duration::from_secs(2), t_raw).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

/// When the answerer disconnects, a client that can answer approvals takes the slot ahead of an
/// attached UI-only client, so approvals stay answerable.
#[tokio::test]
async fn answerer_handoff_prefers_approvals_client_over_attached_ui_only_client() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let _home_guard = EnvGuard::set("MARE_HOME", home.path());
            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "onboarding": { "plugins": false }, "permissions": { "preset": "read-only" } }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let sid = rt.session_id.clone();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(sid.clone()), false);

            let spawn_conn = |rpc: &Rc<RpcRuntime>| {
                let (client, server) = tokio::io::duplex(131072);
                let (sr, sw) = tokio::io::split(server);
                let task = tokio::task::spawn_local(super::serve::serve_inner(
                    rpc.clone(),
                    sr,
                    sw,
                    Principal::Owner,
                    false,
                    None,
                    std::future::pending(),
                ));
                let (cr, cw) = tokio::io::split(client);
                (task, BufReader::new(cr), cw)
            };

            // C: UI only, attached as responder first (a web tab without approvals).
            let (t_c, mut cr_c, mut cw_c) = spawn_conn(&rpc);
            rpc_send(&mut cw_c, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}})).await;
            assert!(read_reply(&mut cr_c, 1).await["error"].is_null());
            rpc_send(&mut cw_c, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
            assert!(read_reply(&mut cr_c, 2).await["error"].is_null());

            // A: UI + approvals, attaches as responder later and takes the answerer over from C.
            let (t_a, mut cr_a, mut cw_a) = spawn_conn(&rpc);
            rpc_send(&mut cw_a, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true,"approvals":true}}})).await;
            assert!(read_reply(&mut cr_a, 1).await["error"].is_null());
            rpc_send(&mut cw_a, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
            assert_eq!(read_reply(&mut cr_a, 2).await["result"]["responder"], true);
            let a_holder = rt.host.answerer.holder().expect("A holds the answerer");

            // B: approvals only.
            let (t_b, mut cr_b, mut cw_b) = spawn_conn(&rpc);
            rpc_send(&mut cw_b, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false,"approvals":true}}})).await;
            assert!(read_reply(&mut cr_b, 1).await["error"].is_null());
            assert_eq!(rt.host.answerer.holder(), Some(a_holder));

            drop((cw_a, cr_a));
            tokio::time::timeout(Duration::from_secs(2), t_a).await.unwrap().unwrap();
            let holder = rt.host.answerer.holder().expect("the answerer is handed on");
            assert_ne!(holder, a_holder);
            let holder_caps = rpc
                .connections
                .borrow()
                .values()
                .filter_map(std::rc::Weak::upgrade)
                .find(|c| c.id == holder)
                .map(|c| c.caps.borrow().clone())
                .expect("the holder is a live connection");
            assert!(holder_caps.approvals, "the new answerer must answer approvals: {holder_caps:?}");

            drop((cw_c, cr_c, cw_b, cr_b));
            tokio::time::timeout(Duration::from_secs(2), t_c).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(2), t_b).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn raw_rpc_ui_select_hands_over_across_disconnect_without_ui_attach() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let _home_guard = EnvGuard::set("MARE_HOME", home.path());
            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let sid = rt.session_id.clone();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(sid.clone()), false);

            let cmds = rt.host.service_table("commands").unwrap();
            rt.host.lua().globals().set("TEST_CMDS_RAW_UI", cmds).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    TEST_CMDS_RAW_UI:register("pick", {
                        run = function()
                            local idx, _, _, _, item_id = mare.ui.select({
                                title = "Pick",
                                items = {
                                    { item_id = "one", label = "One" },
                                    { item_id = "two", label = "Two" },
                                },
                            })
                            return { idx = idx, item_id = item_id }
                        end,
                    })
                    "#,
                )
                .exec()
                .unwrap();

            let (c_ctrl, s_ctrl) = tokio::io::duplex(131072);
            let (sr_ctrl, sw_ctrl) = tokio::io::split(s_ctrl);
            let task_ctrl = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr_ctrl,
                sw_ctrl,
                Principal::Owner,
                true,
                None,
                std::future::pending(),
            ));
            let (cr_ctrl, mut cw_ctrl) = tokio::io::split(c_ctrl);
            let mut cr_ctrl = BufReader::new(cr_ctrl);
            rpc_send(&mut cw_ctrl, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}})).await;
            assert!(read_reply(&mut cr_ctrl, 1).await["error"].is_null());

            let spawn_raw = |rpc: &Rc<RpcRuntime>| {
                let (client, server) = tokio::io::duplex(131072);
                let (sr, sw) = tokio::io::split(server);
                let task = tokio::task::spawn_local(super::serve::serve_inner(
                    rpc.clone(),
                    sr,
                    sw,
                    Principal::Owner,
                    false,
                    None,
                    std::future::pending(),
                ));
                let (cr, cw) = tokio::io::split(client);
                (task, BufReader::new(cr), cw)
            };

            // Both raw RPC clients advertise `ui: true, approvals: true, callbacks: true` without calling `ui.attach`.
            let (t_a, mut cr_a, mut cw_a) = spawn_raw(&rpc);
            rpc_send(&mut cw_a, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true,"approvals":true,"callbacks":true}}})).await;
            assert!(read_reply(&mut cr_a, 1).await["error"].is_null());

            let (t_b, mut cr_b, mut cw_b) = spawn_raw(&rpc);
            rpc_send(&mut cw_b, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true,"approvals":true,"callbacks":true}}})).await;
            assert!(read_reply(&mut cr_b, 1).await["error"].is_null());

            rpc_send(&mut cw_ctrl, json!({"jsonrpc":"2.0","id":10,"method":"commands.run","params":{"session_id":sid,"line":"/pick"}})).await;
            let req_a = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let m = rpc_read(&mut cr_a).await;
                    if m["method"] == "ui.select" {
                        break m;
                    }
                }
            })
            .await
            .expect("client A must receive ui.select");
            assert!(req_a["id"].is_number() || req_a["id"].is_string());

            // Disconnect client A abruptly; client B must inherit answerer WITH caps.ui preserved and receive ui.select.
            drop((cw_a, cr_a));
            tokio::time::timeout(Duration::from_secs(2), t_a).await.unwrap().unwrap();
            assert!(rt.host.answerer.holder().is_some(), "client B must inherit AnswererSlot after client A disconnects");

            let req_b = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let m = rpc_read(&mut cr_b).await;
                    if m["method"] == "ui.select" {
                        break m;
                    }
                }
            })
            .await
            .expect("client B must receive re-offered ui.select without ui.attach");
            rpc_send(&mut cw_b, json!({"jsonrpc":"2.0","id":req_b["id"],"result":{"index":1,"item_id":"two"}})).await;
            let res = read_reply(&mut cr_ctrl, 10).await;
            assert!(res["error"].is_null(), "commands.run must succeed after handover: {res}");
            assert_eq!(res["result"]["result"]["idx"], 2, "{res}");
            assert_eq!(res["result"]["result"]["item_id"], "two", "{res}");

            drop((cw_b, cr_b, cw_ctrl, cr_ctrl));
            tokio::time::timeout(Duration::from_secs(2), t_b).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(2), task_ctrl).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn ui_detach_keeps_client_declined_across_other_responder_disconnect() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let dir = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let _home_guard = EnvGuard::set("MARE_HOME", home.path());
            let opts = mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } }
                }),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let sid = rt.session_id.clone();
            let rpc = RpcRuntime::new(manager, opts, rt.host.clone(), Some(sid.clone()), false);

            let cmds = rt.host.service_table("commands").unwrap();
            rt.host.lua().globals().set("TEST_CMDS_DETACH_DECLINED", cmds).unwrap();
            rt.host
                .lua()
                .load(
                    r#"
                    TEST_CMDS_DETACH_DECLINED:register("pick", {
                        run = function()
                            local idx, err = mare.ui.select({
                                title = "Pick",
                                items = { { item_id = "one", label = "One" } },
                            })
                            return { idx = idx, err = err }
                        end,
                    })
                    "#,
                )
                .exec()
                .unwrap();

            let (c_ctrl, s_ctrl) = tokio::io::duplex(131072);
            let (sr_ctrl, sw_ctrl) = tokio::io::split(s_ctrl);
            let task_ctrl = tokio::task::spawn_local(super::serve::serve_inner(
                rpc.clone(),
                sr_ctrl,
                sw_ctrl,
                Principal::Owner,
                true,
                None,
                std::future::pending(),
            ));
            let (cr_ctrl, mut cw_ctrl) = tokio::io::split(c_ctrl);
            let mut cr_ctrl = BufReader::new(cr_ctrl);
            rpc_send(&mut cw_ctrl, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":false}}})).await;
            assert!(read_reply(&mut cr_ctrl, 1).await["error"].is_null());

            let spawn_web = |rpc: &Rc<RpcRuntime>| {
                let (client, server) = tokio::io::duplex(131072);
                let (sr, sw) = tokio::io::split(server);
                let task = tokio::task::spawn_local(super::serve::serve_inner(
                    rpc.clone(),
                    sr,
                    sw,
                    Principal::Owner,
                    false,
                    None,
                    std::future::pending(),
                ));
                let (cr, cw) = tokio::io::split(client);
                (task, BufReader::new(cr), cw)
            };

            // Both B and C advertise ui: true and attach; B explicitly detaches before C disconnects.
            let (t_b, mut cr_b, mut cw_b) = spawn_web(&rpc);
            rpc_send(&mut cw_b, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}})).await;
            assert!(read_reply(&mut cr_b, 1).await["error"].is_null());
            rpc_send(&mut cw_b, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
            assert_eq!(read_reply(&mut cr_b, 2).await["result"]["responder"], true);

            let (t_c, mut cr_c, mut cw_c) = spawn_web(&rpc);
            rpc_send(&mut cw_c, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.0","capabilities":{"ui":true}}})).await;
            assert!(read_reply(&mut cr_c, 1).await["error"].is_null());
            rpc_send(&mut cw_c, json!({"jsonrpc":"2.0","id":2,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
            assert_eq!(read_reply(&mut cr_c, 2).await["result"]["responder"], true);

            rpc_send(&mut cw_b, json!({"jsonrpc":"2.0","id":3,"method":"ui.detach","params":{"session_id":sid}})).await;
            assert!(read_reply(&mut cr_b, 3).await["error"].is_null());

            // C disconnects: B must remain declined and must NOT reclaim AnswererSlot or receive ui.select.
            drop((cw_c, cr_c));
            tokio::time::timeout(Duration::from_secs(2), t_c).await.unwrap().unwrap();
            assert!(
                rt.host.answerer.holder().is_none(),
                "explicitly detached client B must not be re-promoted when C disconnects"
            );

            rpc_send(&mut cw_ctrl, json!({"jsonrpc":"2.0","id":10,"method":"commands.run","params":{"session_id":sid,"line":"/pick"}})).await;
            let res_declined = tokio::time::timeout(Duration::from_secs(2), read_reply(&mut cr_ctrl, 10))
                .await
                .expect("/pick must fail closed immediately without prompting detached B");
            assert_eq!(res_declined["result"]["result"]["err"], "unavailable", "{res_declined}");
            while let Ok(m) = tokio::time::timeout(Duration::from_millis(80), rpc_read(&mut cr_b)).await {
                assert_ne!(m["method"], "ui.select", "detached client B must not receive ui.select: {m}");
            }

            // Re-attaching explicitly with ui.attach clears ui_declined and restores UI prompting.
            rpc_send(&mut cw_b, json!({"jsonrpc":"2.0","id":4,"method":"ui.attach","params":{"session_id":sid,"responder":true}})).await;
            assert_eq!(read_reply(&mut cr_b, 4).await["result"]["responder"], true);
            rpc_send(&mut cw_ctrl, json!({"jsonrpc":"2.0","id":11,"method":"commands.run","params":{"session_id":sid,"line":"/pick"}})).await;
            let req_b = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let m = rpc_read(&mut cr_b).await;
                    if m["method"] == "ui.select" {
                        break m;
                    }
                }
            })
            .await
            .expect("explicitly re-attached B must receive ui.select");
            rpc_send(&mut cw_b, json!({"jsonrpc":"2.0","id":req_b["id"],"result":{"index":0,"item_id":"one"}})).await;
            let res_ok = read_reply(&mut cr_ctrl, 11).await;
            assert_eq!(res_ok["result"]["result"]["idx"], 1, "{res_ok}");

            drop((cw_b, cr_b, cw_ctrl, cr_ctrl));
            tokio::time::timeout(Duration::from_secs(2), t_b).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(2), task_ctrl).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}
