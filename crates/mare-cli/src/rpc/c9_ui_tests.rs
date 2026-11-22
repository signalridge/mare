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
            assert_eq!(snap["widgets"][0]["id"], "w_persist", "{snap}");
            assert_eq!(snap["widgets"][0]["node"]["spans"][0], "saved widget", "{snap}");
            assert_eq!(snap["editor_hint"], "draft hint", "{snap}");
            assert_eq!(snap["editor_config"]["prompt"], ">>", "{snap}");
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
            assert_eq!(del_miss["error"]["data"]["code"], "ui.keymap_not_found", "{del_miss}");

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
            let (_dir, _guard, rpc, mut cr1, mut cw1, task1, old_sid) = setup_c9_rpc(true).await;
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
                local info = TRANSITION_SVC:info()
                return TRANSITION_SVC:transition({ mode = "new" }, { session_id = info.id, generation = info.generation })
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
async fn tdd_on_revoke_and_ui_detach_isolated_by_session_id() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr1, mut cw1, task1, s1) = setup_c9_rpc(true).await;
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
async fn tdd_peer_cannot_bypass_primary_via_ui_or_keymap() {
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
async fn tdd_editor_submit_validates_before_clearing_draft_and_preserves_attachments() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, mut cr, mut cw, task, sid) = setup_c9_rpc(true).await;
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
                        id: "att-1".into(),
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
            assert!(saw_image_event, "submitted image payload must reach emitted session events");

            drop(cw);
            drop(cr);
            tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[test]
fn tdd_denied_uses_registered_code_not_internal() {
    let err = ui_bridge::denied_for_test("nope");
    let wire = serde_json::to_value(err.normalized()).unwrap();
    assert_eq!(wire["code"], -32000, "{wire}");
    assert_eq!(wire["data"]["code"], "denied", "{wire}");
}

#[tokio::test]
async fn tdd_responder_false_takeover_receives_updates_without_double_delivery() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_dir, _guard, rpc, _cr1, _cw1, task1, sid) = setup_c9_rpc(false).await;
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
                if msg["method"] == "ui.component.update" && msg["params"]["component"] == "widget:w2" {
                    updates += 1;
                } else if msg["method"] == "ui.widget" {
                    ui_widgets += 1;
                }
            }
            assert_eq!(updates, 1, "responder=false takeover must receive ui.component.update once");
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
async fn tdd_ui_detach_preserves_approvals_and_session_close_cancels_ui_and_external_editor_blocks_callback() {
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
async fn c9_legacy_unknown_fields_are_rejected_without_default_session_fallback() {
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
