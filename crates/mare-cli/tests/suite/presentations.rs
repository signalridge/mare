//! Generic presentation lifecycle via public services and native parser/descriptor bindings.
//! No frontend capabilities or mode are replaced; these are headless service tests.
use crate::common::*;

#[tokio::test]
async fn owned_fenced_presenters_snapshot_deduplicate_and_restore_on_dispose() {
    local(async {
        let env = TestEnv::new().await;
        // owners are real plugin ctxs (CK-2 D5): O the main owner, P the provider that goes, D independent
        ctx_probes(&env, &["o", "p", "d"]);
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
        exec(&h, "O, P, D = mare._pctx.o, mare._pctx.p, mare._pctx.d").await;
        exec(&h, r##"
            local settled_tx, settled_rx = mare.task.channel()
            local function watch_doc()
                return function(_, _, state)
                    if state.pending == 0 then
                        settled_tx:send(state.revision)
                    end
                end
            end
            function doc_wait(owner, id, min_revision)
                while true do
                    local value = owner.ui:markdown_snapshot(id)
                    if value and value.pending == 0 and (not min_revision or value.revision >= min_revision) then
                        return value
                    end
                    settled_rx:recv()
                end
            end
            source = "> ```DRAW title\n> same\n> ```\n\n```draw\nsame\n```"
            low = O.ui:markdown_presenter("draw", {render=function(r) return mare.ui.Code("lower:"..r.source,"text") end})
            renders, shared = 0, mare.ui.Code("upper", "text")
            P.ui:markdown_presenter("DRAW", {render=function(r)
                assert(r.session_id and r.session_generation and r.width > 0)
                assert(r.language == "draw" and r.phase == "closed")
                renders = renders + 1
                last_theme = r.theme
                return shared
            end})
            O.ui:markdown_document("same-id", source, {on_update=watch_doc()})
            O.ui:markdown_document("same-id", source.."\ntrailing", {on_update=watch_doc()})
            local current = doc_wait(O, "same-id")
            assert(renders == 2, "unchanged occurrences must retain their work")
            assert(#current.node.blocks == 2 and current.node.blocks[1].start ~= current.node.blocks[2].start)
            shared.code = "mutated after delivery"
            assert(O.ui:markdown_snapshot("same-id").node.blocks[1].node.code == "upper")
            O.ui:markdown_document("same-id", "```draw\nother\n```", {base_node=mare.ui.Indent("x ", mare.ui.Markdown("```draw\nother\n```")), on_update=watch_doc()})
            assert(doc_wait(O,"same-id").node.type == "indent")
            D.ui:markdown_document("same-id", "```draw\nindependent owner\n```", {replay=true, on_update=watch_doc()})
            assert(doc_wait(D,"same-id").source:find("independent owner",1,true))
            assert(O.ui:markdown_snapshot("same-id").source:find("other",1,true))

            local shared_image = mare.ui.image({bytes=mare.crypto.base64_decode("iVBORw0KGgoAAAANSUhEUgAAACAAAAAQCAYAAAB3AH1ZAAAAJElEQVR4nGOQ23Lp/0BihlEHjDpg1AGjDhh1wKgDRh0w0A4AALXQRkwBCanJAAAAAElFTkSuQmCC")})
            local original_image_id = shared_image.image_id
            O.ui:markdown_presenter("cached-image",{render=function() return shared_image end})
            O.ui:markdown_document("cached-images","```cached-image\nx\n```\n\n```cached-image\nx\n```",{viewport={supports_images=true}, on_update=watch_doc()})
            local cached = doc_wait(O,"cached-images").node.blocks
            assert(cached[1].node.image_id ~= cached[2].node.image_id)
            assert(shared_image.image_id == original_image_id, "provider cache must not be mutated")
            assert(O.ui:markdown_snapshot("cached-images").node.blocks[1].node.image_id == cached[1].node.image_id)

            local png_bytes = mare.crypto.base64_decode("iVBORw0KGgoAAAANSUhEUgAAACAAAAAQCAYAAAB3AH1ZAAAAJElEQVR4nGOQ23Lp/0BihlEHjDpg1AGjDhh1wKgDRh0w0A4AALXQRkwBCanJAAAAAElFTkSuQmCC")
            O.ui:markdown_presenter("dual-zoom", {render=function()
                return {
                    compact = mare.ui.image({bytes=png_bytes, max_rows=10, max_cols=40}),
                    expanded = mare.ui.image({bytes=png_bytes, max_rows=120, max_cols=80}),
                }
            end})
            O.ui:markdown_document("dual-zoom-doc", "```dual-zoom\nzoom\n```", {viewport={supports_images=true}, on_update=watch_doc()})
            local dual = doc_wait(O, "dual-zoom-doc")
            assert(dual.node.blocks[1].node.max_rows == 10)
            assert(dual.expanded_node.blocks[1].node.items[1].max_rows == 120)
            assert(dual.expanded_node.blocks[1].node.items[2].type == "code")
            local before_theme = O.ui:markdown_snapshot("same-id").revision
            C.cordis:get('theme'):select("light")
            local themed = doc_wait(O,"same-id", before_theme + 1)
            assert(last_theme.active == "light" and last_theme.code_background)
            local stable_revision = themed.revision
            C.cordis:get("bus"):emit("ui/reflow", {rows=0})
            assert(O.ui:markdown_snapshot("same-id").revision == stable_revision, "unchanged reflow must not loop")
            mare.ui.style("MareCodeBlock", {bg="#123456"})
            C.cordis:get("bus"):emit("ui/reflow", {rows=0})
            assert(doc_wait(O,"same-id", stable_revision + 1).revision > stable_revision and last_theme.code_background == "#123456")
            assert(not pcall(function() O.ui:markdown_document("bad", "x", {viewport={width=0}}) end))
            assert(not pcall(function() O.ui:markdown_document("bad", "x", {surprise=true}) end))
            local before_invalid = O.ui:markdown_snapshot("same-id")
            assert(not pcall(function() O.ui:markdown_document("same-id", "must not publish", {base_node=function()end}) end))
            local after_invalid = O.ui:markdown_snapshot("same-id")
            assert(before_invalid.source == after_invalid.source and before_invalid.revision == after_invalid.revision)
            C_REV_BEFORE_DISPOSE = after_invalid.revision
            D_REV_BEFORE_DISPOSE = D.ui:markdown_snapshot("same-id").revision
        "##).await;
        // the provider plugin goes (its registrations with it) while its owners keep running: a
        // rows-driven unload, not a user's full /reload (which restarts O and D too, 520e66ea)
        unload_plugin(&h.kernel, "ctx-p").await;
        assert!(!plugin_active(&h.kernel, "ctx-p"));
        let restored: bool = eval(&h, r##"
            assert(O == mare._pctx.o and D == mare._pctx.d, "document owners must remain active")
            assert(not pcall(function() return P.ui end), "provider context must be disposed")
            local current = doc_wait(O,"same-id", C_REV_BEFORE_DISPOSE + 1)
            assert(current.node.child.type == "presented_markdown")
            assert(current.node.child.blocks[1].node.code:find("lower:",1,true))
            assert(doc_wait(D,"same-id", D_REV_BEFORE_DISPOSE + 1).node.blocks[1].node.code:find("lower:",1,true))
            low()
            assert(#O.ui:markdown_snapshot("same-id").node.child.blocks == 0)
            local presenters = O.ui:list_markdown_presenters()
            assert(#presenters.data >= 1 and presenters.data[1].language)
            assert(O.ui:markdown_forget("same-id"))
            local ok_missing, err_missing = pcall(function() return O.ui:markdown_snapshot("same-id") end)
            assert(not ok_missing and err_missing.code == "ui.unknown_document", tostring(err_missing))
            assert(D.ui:markdown_snapshot("same-id"))
            return true
        "##).await;
        assert!(restored);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn supersede_cancel_timeout_and_invalid_nodes_keep_source() {
    local(async {
        let env = TestEnv::new().await;
        ctx_probes(&env, &["o"]);
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
        exec(&h, "O = mare._pctx.o").await;
        exec(
            &h,
            r##"
            local settled_tx, settled_rx = mare.task.channel()
            local function watch_doc()
                return function(_, _, state)
                    if state.pending == 0 then
                        settled_tx:send(state.revision)
                    end
                end
            end
            function wait(id, min_revision)
                while true do
                    local value = O.ui:markdown_snapshot(id)
                    if value and value.pending == 0 and (not min_revision or value.revision >= min_revision) then
                        return value
                    end
                    settled_rx:recv()
                end
            end
            local entered_tx, entered_rx = mare.task.channel()
            local release_tx, release_rx = mare.task.channel()
            local done_tx, done_rx = mare.task.channel()
            old_token = nil
            O.ui:markdown_presenter("delayed", {render=function(r)
                if r.source:find("old",1,true) then
                    old_token = r.cancel
                    entered_tx:send(true)
                    release_rx:recv()
                    done_tx:send(true)
                end
                return mare.ui.Code(r.source,"text")
            end})
            O.ui:markdown_document("edit", "```delayed\nold\n```", {on_update=watch_doc()})
            assert(entered_rx:recv())
            O.ui:markdown_document("edit", "```delayed\nnew\n```", {on_update=watch_doc()})
            assert(old_token:is_cancelled())
            assert(wait("edit").node.blocks[1].node.code == "new\n")
            release_tx:send(true)
            assert(done_rx:recv())
            assert(wait("edit").node.blocks[1].node.code == "new\n")
            O.ui:markdown_document("cancel", "```delayed\nold\n```", {on_update=watch_doc()})
            assert(entered_rx:recv())
            assert(O.ui:markdown_cancel("cancel"))
            C.cordis:get("bus"):emit("ui/presentation-invalidate", {})
            release_tx:send(true)
            assert(done_rx:recv())
            local cancelled = wait("cancel")
            assert(cancelled.pending == 0 and not cancelled.enhanced and #cancelled.node.blocks == 0)
            O.ui:markdown_presenter("markdown-image", {render=function() return mare.ui.Markdown("![local](/not-read)") end})
            O.ui:markdown_document("markdown-image", "```markdown-image\ncomplete source\n```", {on_update=watch_doc()})
            assert(not wait("markdown-image").enhanced)
            local timeout_tx, timeout_rx = mare.task.channel()
            O.ui:markdown_presenter("invalid", {render=function() return {type="unknown"} end})
            O.ui:markdown_presenter("errors", {render=function() error("renderer failure") end})
            O.ui:markdown_presenter("timeout", {timeout_ms=5,render=function(r)
                timeout_rx:recv()
                return mare.ui.Code("late", "text")
            end})
            for _, language in ipairs({"invalid","errors","timeout"}) do
                local source = "```"..language.."\ncomplete source\n```"
                O.ui:markdown_document(language,source,{on_update=watch_doc()})
                local result = wait(language)
                assert(result.source == source and not result.enhanced and #result.node.blocks == 0)
            end
            timeout_tx:send(true)
            local old_generation = O.ui:markdown_snapshot("edit").generation
            local late_updates = 0
            O.ui:markdown_document("old-session", "```delayed\nold\n```", {on_update=function() late_updates=late_updates+1 end})
            assert(entered_rx:recv())
            C.cordis:get("session"):new()
            assert(old_token:is_cancelled())
            release_tx:send(true)
            assert(done_rx:recv())
            for _, dropped in ipairs({"edit", "old-session"}) do
                local ok_drop, err_drop = pcall(function() return O.ui:markdown_snapshot(dropped) end)
                assert(not ok_drop and err_drop.code == "ui.unknown_document", tostring(err_drop))
            end
            O.ui:markdown_document("new-session", "```delayed\nnew\n```", {on_update=watch_doc()})
            assert(wait("new-session").generation > old_generation)
            assert(late_updates == 0, "old-session delivered late update after session/new")
        "##,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

// 参考测试：/mnt/riku/ghq/github.com/deepseek-ai/deepseek-harness/python/sdk/tests/test_client.py#L506
#[tokio::test]
async fn render_done_correlates_unique_requests_across_same_block_rerender() {
    local(async {
        let env = TestEnv::new().await;
        ctx_probes(&env, &["o"]);
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
        exec(&h, "O = mare._pctx.o").await;
        let ok: bool = eval(
            &h,
            r##"
            local entered_tx, entered_rx = mare.task.channel()
            local release_a_tx, release_a_rx = mare.task.channel()
            local release_b_tx, release_b_rx = mare.task.channel()
            local done_tx, done_rx = mare.task.channel()
            C.cordis:on("ui/presentation-render-done", function(ev)
                done_tx:send(ev)
            end)
            local reqs = {}
            O.ui:markdown_presenter("rerender", {
                render = function(r)
                    reqs[#reqs + 1] = {
                        request_id = r.request_id,
                        block_id = r.block_id,
                        generation = r.generation,
                        revision = r.revision,
                    }
                    entered_tx:send(#reqs)
                    if #reqs == 1 then
                        release_a_rx:recv()
                    else
                        release_b_rx:recv()
                    end
                    return mare.ui.Code("ok:" .. tostring(r.revision), "text")
                end,
            })
            O.ui:markdown_document("doc", "```rerender\nsame\n```")
            assert(entered_rx:recv() == 1)
            -- Force a same-block, same-generation rerender at a new revision while A is in-flight.
            C.cordis:get('theme'):select("light")
            assert(entered_rx:recv() == 2)
            local a, b = reqs[1], reqs[2]
            assert(a.request_id ~= nil and b.request_id ~= nil and a.request_id ~= b.request_id, "unique request_id required")
            assert(a.block_id == b.block_id and a.generation == b.generation and a.revision ~= b.revision)
            release_a_tx:send(true)
            local ev1 = done_rx:recv()
            assert(ev1.request_id == a.request_id and ev1.revision == a.revision and ev1.accepted == false)
            release_b_tx:send(true)
            local ev2 = done_rx:recv()
            assert(ev2.request_id == b.request_id and ev2.revision == b.revision and ev2.accepted == true)
            return true
            "##,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await
}

#[test]
fn real_rpc_frontend_consumes_native_positions_and_png_descriptions() {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use base64::Engine as _;
    use image::ImageEncoder as _;
    use serde_json::{Value, json};

    fn png_bytes(variant: bool) -> Vec<u8> {
        let (width, height) = if variant { (16, 32) } else { (32, 16) };
        let color = if variant { [200, 30, 50, 255] } else { [30, 180, 210, 255] };
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba(color));
        let mut buf = Vec::new();
        image::codecs::png::PngEncoder::new(&mut buf)
            .write_image(img.as_raw(), width, height, image::ExtendedColorType::Rgba8)
            .unwrap();
        buf
    }

    fn html_escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    }

    fn component_html(node: &Value, expected_png: &[u8]) -> String {
        let kind = node["type"].as_str().unwrap();
        match kind {
            "image" => {
                assert!(node.get("bytes").is_none() && node.get("path").is_none());
                let data = node["data"].as_str().unwrap();
                let raw = base64::engine::general_purpose::STANDARD.decode(data).unwrap();
                assert_eq!(raw, expected_png);
                let w = u32::from_be_bytes(raw[16..20].try_into().unwrap());
                let h = u32::from_be_bytes(raw[20..24].try_into().unwrap());
                assert_eq!((w, h), (32, 16));
                format!("<img alt=\"diagram\" src=\"data:image/png;base64,{data}\">")
            }
            "lines" => node["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|child| component_html(child, expected_png))
                .collect::<String>(),
            "code" => format!("<pre>{}</pre>", html_escape(node["code"].as_str().unwrap())),
            "presented_markdown" => {
                let source = node["text"].as_str().unwrap().as_bytes();
                let mut cursor = 0usize;
                let mut pieces = Vec::new();
                for block in node["blocks"].as_array().unwrap() {
                    let start = block["start"].as_u64().unwrap() as usize;
                    let end = block["end"].as_u64().unwrap() as usize;
                    assert!(cursor <= start && start < end && end <= source.len());
                    pieces.push(format!(
                        "<pre>{}</pre>",
                        html_escape(std::str::from_utf8(&source[cursor..start]).unwrap())
                    ));
                    pieces.push(component_html(&block["node"], expected_png));
                    cursor = end;
                }
                pieces.push(format!("<pre>{}</pre>", html_escape(std::str::from_utf8(&source[cursor..]).unwrap())));
                pieces.join("")
            }
            other => panic!("unsupported fixture component: {other}"),
        }
    }

    let expected_png = png_bytes(false);
    let encoded = base64::engine::general_purpose::STANDARD.encode(&expected_png);
    let other = base64::engine::general_purpose::STANDARD.encode(png_bytes(true));

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let plugins_dir = home.join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("presentation-fixture.lua"),
        format!(
            "return {{name='presentation-fixture',inject={{'ui','session'}},apply=function(ctx)\n\
            ctx:on('ui/caps',function(c, next) local p=mare.env('PRESENTATION_CAPS_REPORT'); if p then mare.fs.write(p,mare.json.encode({{mode=mare.mode,caps=c}})) end; return next(c) end)\n\
            ctx:on('agent/end',function() local p=mare.env('PRESENTATION_SESSION_REPORT'); if p then mare.fs.write(p,mare.json.encode(ctx.session:info())) end end)\n\
            local slow_done_tx, slow_done_rx = mare.task.channel()\n\
            ctx.ui:markdown_presenter('drawing',{{render=function(r)\n\
            if r.source:find('rpc-cancel',1,true) then r.cancel:wait(); slow_done_tx:send(true) elseif r.source:find('slow-cancel',1,true) then r.cancel:wait() elseif r.source:find('fence',1,true) then slow_done_rx:recv() elseif r.source:find('slow',1,true) then mare.task.sleep(200) end\n\
            return mare.ui.Lines({{mare.ui.Code('viewport:'..r.width,'text'),\n\
            mare.ui.image{{bytes=mare.crypto.base64_decode((r.source:find('cancel',1,true)) and '{other}' or '{encoded}'),max_rows=8,max_cols=40}}}})\n\
            end}})\nend}}\n"
        ),
    )
    .unwrap();

    let env = BTreeMap::from([("MARE_HOME".to_string(), home.display().to_string())]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--no-session", "--yolo", "--model", "faux/echo"], &env, &work);
    let presentations: Rc<RefCell<Vec<Value>>> = Rc::new(RefCell::new(Vec::new()));
    let pres_clone = presentations.clone();
    client.on_method = Some(Box::new(move |_, msg| {
        if msg.get("method").and_then(Value::as_str) == Some("ui.markdown_changed") {
            pres_clone.borrow_mut().push(msg["params"].clone());
            return true;
        }
        false
    }));

    let init = client.call("initialize", json!({ "protocolVersion": "2.0" }));
    let session_id = init["session_id"].as_str().expect("initialize must include session_id").to_string();

    let settled = |c: &mut crate::common::rpc::RpcClient, identity: &str| -> Value {
        let is_settled = |v: &Value| v["pending"].as_u64() == Some(0);
        let result = c.call("ui.markdown_snapshot", json!({ "session_id": session_id, "id": identity }));
        if !result.is_null() && is_settled(&result) {
            return result;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            let Some(msg) = c.read_timeout(rem) else {
                break;
            };
            c.dispatch(msg);
            if presentations.borrow().iter().rev().any(|note| note["id"] == identity && is_settled(note)) {
                return c.call("ui.markdown_snapshot", json!({ "session_id": session_id, "id": identity }));
            }
        }
        panic!(
            "presentation did not settle: {identity}; last snapshot: {:?}; presentations: {:?}",
            c.call("ui.markdown_snapshot", json!({ "session_id": session_id, "id": identity })),
            presentations.borrow()
        );
    };

    for legacy in [
        "ui.markdown.present",
        "ui.markdown.snapshot",
        "ui.markdown.cancel",
        "ui.markdown.release",
        "ui.markdown.presenters",
    ] {
        let err = client.call_err(legacy, json!({}));
        assert_eq!(err["code"], -32601, "legacy method {legacy} must be removed: {err}");
    }
    assert!(
        client.call("ui.list_markdown_presenters", json!({}))["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["language"] == "drawing")
    );
    let source = "前置\n\n> ~~~DRAWING info\n> same\n> ~~~\n\n```drawing\nsame\n```\n\nafter";
    let result = client.call(
        "ui.markdown_document",
        json!({
            "session_id": session_id,
            "id": "document",
            "source": source,
            "viewport": { "supports_images": true, "width": 50 }
        }),
    );
    assert_eq!(result["source"], source);
    assert_eq!(result["session_id"], session_id);
    let result = settled(&mut client, "document");
    assert!(result["enhanced"] == true && result["node"]["blocks"].as_array().unwrap().len() == 2, "{result}");
    let document = component_html(&result["node"], &expected_png);
    assert!(
        document.matches("<img alt=\"diagram\"").count() == 2
            && document.contains("前置")
            && document.contains("after")
    );
    assert!(
        presentations.borrow().last().is_some_and(|p| p["id"] == "document" && p["session_id"] == session_id),
        "ui.markdown_changed must carry session_id: {:?}",
        presentations.borrow().last()
    );
    let result_json = serde_json::to_string(&result).unwrap();
    assert!(!result_json.contains("cancel") && !result_json.contains("userdata"));

    client.call(
        "ui.markdown_document",
        json!({
            "session_id": session_id,
            "id": "document",
            "source": source,
            "viewport": { "supports_images": true, "width": 30 }
        }),
    );
    let resized = settled(&mut client, "document");
    assert!(resized["revision"].as_u64().unwrap() > result["revision"].as_u64().unwrap());
    let before_ids: Vec<&Value> =
        result["node"]["blocks"].as_array().unwrap().iter().map(|b| &b["node"]["items"][1]["image_id"]).collect();
    let after_ids: Vec<&Value> =
        resized["node"]["blocks"].as_array().unwrap().iter().map(|b| &b["node"]["items"][1]["image_id"]).collect();
    assert_eq!(before_ids, after_ids, "occurrence image identity must survive profile updates");
    assert_eq!(resized["node"]["blocks"][0]["node"]["items"][0]["code"], "viewport:30");

    client.call(
        "ui.markdown_document",
        json!({
            "session_id": session_id,
            "id": "plain",
            "source": source,
            "viewport": { "supports_images": false }
        }),
    );
    let plain = settled(&mut client, "plain");
    assert!(plain["source"] == source && plain["enhanced"] == false && plain["node"]["blocks"] == json!([]));

    client.call(
        "ui.markdown_document",
        json!({
            "session_id": session_id,
            "id": "open",
            "source": "```drawing\nopen",
            "viewport": { "supports_images": true }
        }),
    );
    assert_eq!(settled(&mut client, "open")["enhanced"], false);

    client.call(
        "ui.markdown_document",
        json!({
            "session_id": session_id,
            "id": "cancel",
            "source": "```drawing\nrpc-cancel\n```",
            "viewport": { "supports_images": true }
        }),
    );
    assert_eq!(client.call("ui.markdown_cancel", json!({ "session_id": session_id, "id": "cancel" })), json!({}));
    client.call(
        "ui.markdown_document",
        json!({
            "session_id": session_id,
            "id": "fence-wait",
            "source": "```drawing\nfence\n```",
            "viewport": { "supports_images": true }
        }),
    );
    settled(&mut client, "fence-wait");
    assert_eq!(settled(&mut client, "cancel")["enhanced"], false);
    assert_eq!(client.call("ui.markdown_forget", json!({ "session_id": session_id, "id": "cancel" })), json!({}));
    let err = client.call_err("ui.markdown_snapshot", json!({ "session_id": session_id, "id": "cancel" }));
    assert_eq!(err["data"]["code"], "ui.unknown_document", "{err}");

    let missing_sess = client.call_err("ui.markdown_snapshot", json!({ "id": "document" }));
    assert_eq!(missing_sess["data"]["code"], "invalid_arguments", "{missing_sess}");
    let bad_vp = client.call_err(
        "ui.markdown_document",
        json!({ "session_id": session_id, "id": "bad", "source": "x", "viewport": { "width": 0 } }),
    );
    assert_eq!(bad_vp["data"]["code"], "invalid_arguments", "{bad_vp}");
    let bad_extra = client.call_err(
        "ui.markdown_document",
        json!({ "session_id": session_id, "id": "bad", "source": "x", "extra": true }),
    );
    assert_eq!(bad_extra["data"]["code"], "invalid_arguments", "{bad_extra}");
    let bad_id =
        client.call_err("ui.markdown_document", json!({ "session_id": session_id, "id": "bad\nid", "source": "x" }));
    assert_eq!(bad_id["data"]["code"], "invalid_arguments", "{bad_id}");
    client.shutdown_and_wait();
}

// Unix-only: asserts raw Kitty graphics APC sequences (`\x1b_G...`) which ConPTY does not pass through.
#[cfg(unix)]
mod pty_graphics {
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use base64::Engine as _;
    use serde_json::{Value, json};

    use crate::common::*;

    const PRESENTER_LUA: &str = include_str!("../fixtures/presentation_fixture.lua");

    struct ImageRecord {
        size: (u32, u32),
        identity: (u64, u64),
        offset: usize,
        png: Vec<u8>,
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    fn sum_cuf_offsets(prefix: &[u8]) -> usize {
        let mut total = 0;
        let mut i = 0;
        while i + 2 < prefix.len() {
            if prefix[i] == 0x1b && prefix[i + 1] == b'[' {
                let mut j = i + 2;
                while j < prefix.len() && prefix[j].is_ascii_digit() {
                    j += 1;
                }
                if j > i + 2
                    && j < prefix.len()
                    && prefix[j] == b'C'
                    && let Ok(s) = std::str::from_utf8(&prefix[i + 2..j])
                    && let Ok(v) = s.parse::<usize>()
                {
                    total += v;
                }
                i = j;
            } else {
                i += 1;
            }
        }
        total
    }

    fn image_records(raw: &[u8]) -> Vec<ImageRecord> {
        let mut payloads = Vec::new();
        let mut pending: Option<(Vec<u8>, (u64, u64), usize)> = None;
        let mut pos = 0;
        while let Some(rel) = find_subslice(&raw[pos..], b"\x1b_G") {
            let start = pos + rel;
            let body_start = start + 3;
            let Some(end_rel) = find_subslice(&raw[body_start..], b"\x1b\\") else {
                break;
            };
            let chunk = &raw[body_start..body_start + end_rel];
            pos = body_start + end_rel + 2;

            let Some(semi) = chunk.iter().position(|&b| b == b';') else {
                continue;
            };
            let options = &chunk[..semi];
            let data = &chunk[semi + 1..];

            let mut is_transmit = false;
            let mut has_m = false;
            let mut more = false;
            let mut id = None;
            let mut placement = 0u64;
            for field in options.split(|&b| b == b',') {
                if field == b"a=T" {
                    is_transmit = true;
                } else if field == b"m=1" {
                    has_m = true;
                    more = true;
                } else if field == b"m=0" {
                    has_m = true;
                    more = false;
                } else if let Some(val) = field.strip_prefix(b"i=") {
                    id = std::str::from_utf8(val).ok().and_then(|s| s.parse().ok());
                } else if let Some(val) = field.strip_prefix(b"p=") {
                    placement = std::str::from_utf8(val).ok().and_then(|s| s.parse().ok()).unwrap_or(0);
                }
            }

            if is_transmit {
                let line_start = raw[..start].iter().rposition(|&b| b == b'\r').map_or(0, |i| i + 1);
                let offset = sum_cuf_offsets(&raw[line_start..start]);
                let ident = (id.expect("kitty image id"), placement);
                pending = Some((data.to_vec(), ident, offset));
            } else if has_m && let Some((buf, _, _)) = &mut pending {
                buf.extend_from_slice(data);
            } else {
                continue;
            }

            if !more && let Some((b64, identity, offset)) = pending.take() {
                let png = base64::engine::general_purpose::STANDARD.decode(&b64).expect("valid base64 PNG");
                let img = image::load_from_memory_with_format(&png, image::ImageFormat::Png).expect("valid PNG image");
                payloads.push(ImageRecord { size: (img.width(), img.height()), identity, offset, png });
            }
        }
        payloads
    }

    struct PresentationPty {
        pty: PtySession,
        session_report: PathBuf,
        new_report: PathBuf,
        reflow_report: PathBuf,
        cancel_started: PathBuf,
    }

    fn start_presentation_pty(
        script: Value,
        extra_args: &[&str],
        images: bool,
        wait_agent_end: bool,
    ) -> PresentationPty {
        let answered = Arc::new(AtomicBool::new(false));
        let answered_cb = answered.clone();
        let version: &'static [u8] = if images { b"kitty(0.40.0)" } else { b"plain-test-terminal(1.0)" };

        let mut cmd = MareCmd::new()
            .args(std::iter::once("--yolo").chain(extra_args.iter().copied()))
            .faux(script)
            .plugin("presentation-fixture", PRESENTER_LUA)
            .env("TERM_PROGRAM", "mare-test-pty");
        let session_report = cmd.home_path().join("session.json");
        let cancel_started = cmd.home_path().join("cancel-started");
        cmd =
            cmd.env("PRESENTATION_SESSION_REPORT", &session_report).env("PRESENTATION_CANCEL_STARTED", &cancel_started);
        if wait_agent_end {
            cmd = cmd.env("PRESENTATION_WAIT_AGENT_END", "1");
        }
        let (cmd, caps_report) = cmd.report("ui/caps");
        let (cmd, ready_report) = cmd.report("ui/ready");
        let (cmd, new_report) = cmd.report("session/new");
        let (cmd, reflow_report) = cmd.report("ui/reflow");
        let cmd = cmd.respond(move |buf| {
            if !answered_cb.load(Ordering::Relaxed)
                && find_subslice(buf, b"\x1b[c").is_some()
                && find_subslice(buf, b"\x1b[>q").is_some()
            {
                answered_cb.store(true, Ordering::Relaxed);
                let mut reply = Vec::new();
                reply.extend_from_slice(b"\x1bP>|");
                reply.extend_from_slice(version);
                reply.extend_from_slice(b"\x1b\\\x1b[6;16;8t\x1b[3;1R\x1b[?62;22c");
                Some(reply)
            } else {
                None
            }
        });
        let p = cmd.pty(100, 30);
        let caps = p.wait_file(&caps_report);
        assert!(answered.load(Ordering::Relaxed), "native XTVERSION probe was not answered");
        let expected = if images { "kitty" } else { "none" };
        assert_eq!(caps["images"], expected, "caps: {caps}");
        p.wait_file(&ready_report);
        PresentationPty { pty: p, session_report, new_report, reflow_report, cancel_started }
    }

    #[test]
    fn late_updates_replay_and_narrow_resize() {
        let script = json!([{
            "text": "before\n\n> ```drawing\n> slow\n> ```\n\n- list\n\n  > ```drawing\n  > slow\n  > ```\n\nafter"
        }]);
        let PresentationPty { pty: mut p, session_report, .. } = start_presentation_pty(script, &[], true, true);
        p.send(b"render a diagram\r");
        p.wait_raw("2 kitty images", |raw| {
            image_records(raw).iter().map(|r| r.identity).collect::<BTreeSet<_>>().len() >= 2
        });
        let records = image_records(&p.bytes());
        let offsets: BTreeSet<usize> = records.iter().map(|r| r.offset).collect();
        assert!(offsets.contains(&4) && offsets.contains(&6), "expected offsets 4 and 6, got {offsets:?}");
        let pngs: BTreeSet<&[u8]> = records.iter().map(|r| r.png.as_slice()).collect();
        assert_eq!(pngs.len(), 1, "same PNG data must remain unchanged across occurrences");
        let session = p.wait_file(&session_report);
        let raw = p.bytes();
        assert!(
            find_subslice(&raw, b"before").is_some() && find_subslice(&raw, b"after").is_some(),
            "missing before/after in PTY output:\n{}",
            p.screen()
        );
        let session_path = session["path"].as_str().expect("session path").to_string();
        p.send(b"\x04");
        p.wait_exit(15);

        let answered = Arc::new(AtomicBool::new(false));
        let answered_cb = answered.clone();
        let cmd = MareCmd::new()
            .args(["--yolo", "--resume", &session_path])
            .plugin("presentation-fixture", PRESENTER_LUA)
            .env("TERM_PROGRAM", "mare-test-pty");
        let (cmd, caps_report) = cmd.report("ui/caps");
        let (cmd, ready_report) = cmd.report("ui/ready");
        let mut resumed = cmd
            .respond(move |buf| {
                if !answered_cb.load(Ordering::Relaxed)
                    && find_subslice(buf, b"\x1b[c").is_some()
                    && find_subslice(buf, b"\x1b[>q").is_some()
                {
                    answered_cb.store(true, Ordering::Relaxed);
                    Some(b"\x1bP>|kitty(0.40.0)\x1b\\\x1b[6;16;8t\x1b[3;1R\x1b[?62;22c".to_vec())
                } else {
                    None
                }
            })
            .pty(100, 30);
        resumed.wait_file(&caps_report);
        resumed.wait_screen("resume prompt or ready", |s| {
            s.contains("recorded in another directory") || ready_report.exists()
        });
        if resumed.screen().contains("recorded in another directory") {
            resumed.send(b"\x1b[B\r");
        }
        resumed.wait_file(&ready_report);
        resumed.wait_raw("replayed kitty images", |raw| !image_records(raw).is_empty());
        let mark = resumed.bytes().len();
        resumed.resize(40, 30);
        resumed.wait_raw("narrow resize graphics", |raw| {
            raw.len() > mark
                && find_subslice(&raw[mark..], b"viewport:40").is_some()
                && !image_records(&raw[mark..]).is_empty()
        });
        assert!(resumed.running());
        resumed.send(b"\x04");
        resumed.wait_exit(15);
    }

    // 参考测试：/mnt/riku/ghq/github.com/deepseek-ai/deepseek-harness/python/sdk/tests/test_client.py#L506
    #[test]
    fn cancelled_turn_and_no_image_terminal() {
        let body = format!("```drawing\nslow-cancel\n```\n\nCANCEL-TAIL {}", "pending ".repeat(300));
        let script = json!([
            { "text": body, "delay_ms": 30 },
            { "text": "```drawing\nnew generation\n```" }
        ]);
        let PresentationPty { pty: mut p, cancel_started, reflow_report, .. } =
            start_presentation_pty(script, &["--no-session"], true, false);
        p.send(b"cancel diagram\r");
        p.wait_raw("CANCEL-TAIL", |raw| find_subslice(raw, b"CANCEL-TAIL").is_some());
        let first_cancel = p.wait_file(&cancel_started);
        assert_eq!(first_cancel["seq"], 1);
        // Force a same-block, same-generation re-render at a new revision while render 1 is in-flight.
        let _ = std::fs::remove_file(&cancel_started);
        p.resize(97, 30);
        let second_cancel = p.wait_file(&cancel_started);
        assert_eq!(second_cancel["seq"], 2);
        assert_ne!(second_cancel["request_id"], first_cancel["request_id"]);
        assert_ne!(second_cancel["revision"], first_cancel["revision"]);
        assert!(
            find_subslice(&p.bytes(), b"CANCEL-BARRIER-2").is_none(),
            "superseded render A must not arm CANCEL-BARRIER-2 while render B is still in-flight"
        );
        p.send(b"\x03");
        p.wait_text("interrupted", |s| s.to_ascii_lowercase().contains("interrupted"));
        // Timing-independent terminal output barrier: `slow-cancel` arms `CANCEL-BARRIER-<seq>`
        // only when `ui/presentation-render-done` fires with matching request_id/revision/
        // generation/block_id and `accepted == false`, and all pending cancelled renders settle.
        // Then trigger a resize reflow (`ui/reflow`) so any debounced `BlockUpdate` replay and
        // background image preparation run before we proceed, and again after the next turn's
        // image so cached images are flushed before `wait_exit` drains PTY.
        p.wait_raw("CANCEL-BARRIER-2", |raw| find_subslice(raw, b"CANCEL-BARRIER-2").is_some());
        let _ = std::fs::remove_file(&reflow_report);
        p.resize(99, 30);
        p.wait_file(&reflow_report);
        assert!(image_records(&p.bytes()).is_empty(), "cancelled occurrence produced late image bytes");
        p.send(b"next\r");
        p.wait_raw("next turn image", |raw| !image_records(raw).is_empty());
        let mark = p.bytes().len();
        let _ = std::fs::remove_file(&reflow_report);
        p.resize(98, 30);
        p.wait_file(&reflow_report);
        p.wait_raw("rescaled next turn image", |raw| !image_records(&raw[mark..]).is_empty());
        p.send(b"\x03\x03");
        p.wait_exit(15);
        let recs = image_records(&p.bytes());
        assert!(!recs.is_empty(), "expected next turn image");
        for rec in recs {
            assert!(rec.size.0 >= rec.size.1, "stale cancelled variant leaked: {:?}", rec.size);
        }

        let script = json!([{ "text": "```drawing\nslow\ncomplete source\n```" }]);
        let PresentationPty { pty: mut plain, session_report, .. } =
            start_presentation_pty(script, &["--no-session"], false, false);
        plain.send(b"source\r");
        plain.wait_raw("complete source", |raw| find_subslice(raw, b"complete source").is_some());
        plain.wait_file(&session_report);
        assert!(image_records(&plain.bytes()).is_empty());
        let sc = plain.screen();
        assert!(sc.contains("slow") && sc.contains("complete source"), "screen:\n{sc}");
        plain.send(b"\x03\x03");
        plain.wait_exit(15);
    }

    #[test]
    fn partial_stream_and_old_generation_rejected() {
        let body = format!("lead\n\n```drawing\nslow\n```\n\n{}PARTIAL-DONE", "tail ".repeat(150));
        let PresentationPty { pty: mut p, session_report, .. } =
            start_presentation_pty(json!([{ "text": body, "delay_ms": 8 }]), &["--no-session"], true, false);
        p.send(b"stream\r");
        p.wait_raw("early stream image", |raw| !image_records(raw).is_empty());
        assert!(!p.screen().contains("PARTIAL-DONE"), "image must replace a partially committed stream");
        p.wait_raw("PARTIAL-DONE", |raw| find_subslice(raw, b"PARTIAL-DONE").is_some());
        p.wait_file(&session_report);
        assert!(p.screen().contains("PARTIAL-DONE"));
        let ids: BTreeSet<_> = image_records(&p.bytes()).into_iter().map(|r| r.identity).collect();
        assert_eq!(ids.len(), 1, "identity must survive stream updates");
        p.send(b"\x03\x03");
        p.wait_exit(15);

        let script = json!([
            { "text": "```drawing\nslow-cancel\n```\n\nAFTER-GEN" },
            { "text": "```drawing\nnew scope\n```" }
        ]);
        let PresentationPty { pty: mut p, new_report, reflow_report, cancel_started, .. } =
            start_presentation_pty(script, &["--no-session"], true, false);
        p.send(b"old scope\r");
        p.wait_raw("AFTER-GEN", |raw| find_subslice(raw, b"AFTER-GEN").is_some());
        p.wait_file(&cancel_started);
        let _ = std::fs::remove_file(&new_report);
        p.send(b"/new");
        p.wait_screen("/new", |s| s.contains("/new"));
        p.send(b"\r");
        p.wait_file(&new_report);
        // Same `UiCmd` FIFO barrier + resize reflow + PTY exit drain as `cancelled_turn_and_no_image_terminal`.
        p.wait_raw("CANCEL-BARRIER-1", |raw| find_subslice(raw, b"CANCEL-BARRIER-1").is_some());
        let _ = std::fs::remove_file(&reflow_report);
        p.resize(99, 30);
        p.wait_file(&reflow_report);
        assert!(image_records(&p.bytes()).is_empty(), "old generation emitted a late graph");
        p.send(b"new scope\r");
        p.wait_raw("new scope image", |raw| !image_records(raw).is_empty());
        let mark = p.bytes().len();
        let _ = std::fs::remove_file(&reflow_report);
        p.resize(98, 30);
        p.wait_file(&reflow_report);
        p.wait_raw("rescaled new scope image", |raw| !image_records(&raw[mark..]).is_empty());
        p.send(b"\x03\x03");
        p.wait_exit(15);
        let recs = image_records(&p.bytes());
        assert!(!recs.is_empty(), "expected new scope image");
        for rec in recs {
            assert!(rec.size.0 >= rec.size.1, "stale old generation variant leaked: {:?}", rec.size);
        }
    }
}

fn node_images(
    node: &mare_shared::ui::Node,
    out_resources: &mut Vec<mare_shared::image_resource::Reference>,
    out_bytes: &mut Vec<Vec<u8>>,
) {
    use mare_shared::ui::Node;
    match node {
        Node::Image { resource, bytes, fallback, .. } => {
            if let Some(r) = resource {
                out_resources.push(r.clone());
            }
            if let Some(b) = bytes {
                out_bytes.push(b.to_vec());
            }
            if let Some(fb) = fallback {
                node_images(fb, out_resources, out_bytes);
            }
        }
        Node::PresentedMarkdown { blocks, .. } => {
            for child in blocks.values() {
                node_images(child, out_resources, out_bytes);
            }
        }
        Node::Lines(items) | Node::Row(items) => {
            for item in items {
                node_images(item, out_resources, out_bytes);
            }
        }
        Node::Indent { child, .. } | Node::Clip { child, .. } | Node::Block { child, .. } => {
            node_images(child, out_resources, out_bytes);
        }
        Node::Split { left, right, .. } => {
            node_images(left, out_resources, out_bytes);
            node_images(right, out_resources, out_bytes);
        }
        Node::Frames { frames, still, .. } => {
            for f in frames {
                node_images(f, out_resources, out_bytes);
            }
            node_images(still, out_resources, out_bytes);
        }
        _ => {}
    }
}

#[tokio::test]
async fn tui_transcript_keeps_artifact_image_and_bytes_across_cached_updates() {
    local(async {
        use mare_shared::ui::{Mode, Node, UiCmd, UiShared};
        use serde_json::json;
        let env = TestEnv::new().await;
        let ui = UiShared::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *ui.tx.write().unwrap() = Some(tx);
        *ui.caps.write().unwrap() = json!({ "images": "kitty" });
        let body = format!("lead\n\n```artimg\nbox\n```\n\n```rawimg\nbox\n```\n\n{}DONE", "tail ".repeat(80));
        let mut opts = env.host().faux(json!([{ "text": body, "delay_ms": 2 }])).opts;
        opts.mode = Mode::Tui;
        let h = mare_host::Host::with_ui(opts, ui.clone()).await.unwrap();
        assert!(h.kernel.problems().is_empty(), "plugin problems: {:?}", h.kernel.problems());
        expose(&h);
        exec(
            &h,
            r##"
            local png = mare.crypto.base64_decode("iVBORw0KGgoAAAANSUhEUgAAACAAAAAQCAYAAAB3AH1ZAAAAJElEQVR4nGOQ23Lp/0BihlEHjDpg1AGjDhh1wKgDRh0w0A4AALXQRkwBCanJAAAAAElFTkSuQmCC")
            TEST_CLOSE_RES = mare.ui.image_resolver("b12a-art", function() return png end)
            TEST_UI = C.cordis:get("ui")
            TEST_UI:markdown_presenter("artimg", {
                requires_artifact_images = true,
                render = function()
                    return mare.ui.image({ resource = mare.ui.image_resource("b12a-art", "art-k1", 32, 16) })
                end,
            })
            TEST_UI:markdown_presenter("rawimg", {
                render = function()
                    return mare.ui.image({ bytes = png })
                end,
            })
            DONE_TX, DONE_RX = mare.task.channel()
            C.cordis:on("agent/end", function() DONE_TX:send(true) end)
            "##,
        )
        .await;

        while rx.try_recv().is_ok() {}
        exec(
            &h,
            r#"
            assert(C.cordis:get("agent"):prompt("go"))
            assert(DONE_RX:recv())
            "#,
        )
        .await;

        let mut last_assistant_node: Option<Node> = None;
        let mut warnings = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                UiCmd::BlockPush { kind, patch, .. } if kind == "assistant" => {
                    if let Some(n) = patch.node {
                        last_assistant_node = Some(n);
                    }
                }
                UiCmd::BlockUpdate { patch, .. } => {
                    if let Some(n) = patch.node {
                        last_assistant_node = Some(n);
                    }
                }
                UiCmd::Notify { text, .. } => warnings.push(text),
                _ => {}
            }
        }
        assert!(
            !warnings.iter().any(|w| w.contains("unavailable") || w.contains("resolver_id")),
            "unexpected presentation error warning: {warnings:?}"
        );
        let final_node = last_assistant_node.expect("expected final assistant block node");
        let mut resources = Vec::new();
        let mut bytes = Vec::new();
        node_images(&final_node, &mut resources, &mut bytes);
        assert!(
            resources.iter().any(|r| r.key.as_ref() == "art-k1" && r.resolver.id() != 0),
            "final TUI node lost artifact_image resource: {final_node:?}"
        );
        assert!(!bytes.is_empty(), "final TUI node lost inline bytes image after cached update: {final_node:?}");
        let node_debug = format!("{final_node:?}");
        assert!(node_debug.contains("DONE"), "final TUI node missed trailing DONE update (likely threw in update): {node_debug}");

        exec(&h, "if TEST_CLOSE_RES then TEST_CLOSE_RES() end").await;
        h.shutdown().await;
    })
    .await;
}

#[test]
fn rpc_markdown_snapshot_changed_and_transform_project_registered_secrets() {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    const SECRET: &str = "B12A_TOP_SECRET_VALUE_98765";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let plugins_dir = home.join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("secret-fixture.lua"),
        format!(
            "return {{ name = 'secret-fixture', inject = {{ 'ui' }}, apply = function(ctx)\n\
                mare.projection.register('{SECRET}')\n\
                ctx.ui:markdown_presenter('secblock', {{\n\
                    render = function(r)\n\
                        return mare.ui.Text('node:' .. r.source .. ':{SECRET}')\n\
                    end\n\
                }})\n\
                ctx.ui:markdown_transform(function(text)\n\
                    return text .. '\\ntransformed:{SECRET}'\n\
                end)\n\
            end }}\n"
        ),
    )
    .unwrap();

    let env = BTreeMap::from([("MARE_HOME".to_string(), home.display().to_string())]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--no-session", "--yolo", "--model", "faux/echo"], &env, &work);
    let notifications: Rc<RefCell<Vec<Value>>> = Rc::new(RefCell::new(Vec::new()));
    let notes_clone = notifications.clone();
    client.on_method = Some(Box::new(move |_, msg| {
        if msg.get("method").and_then(Value::as_str) == Some("ui.markdown_changed") {
            notes_clone.borrow_mut().push(msg["params"].clone());
            return true;
        }
        false
    }));

    let init = client.call("initialize", json!({ "protocolVersion": "2.0" }));
    let session_id = init["session_id"].as_str().unwrap().to_string();

    let initial = client.call(
        "ui.markdown_document",
        json!({
            "session_id": session_id,
            "id": "sec-doc",
            "source": format!("```secblock\nhello {SECRET}\n```")
        }),
    );
    let initial_str = serde_json::to_string(&initial).unwrap();
    assert!(!initial_str.contains(SECRET), "secret leaked in ui.markdown_document response: {initial_str}");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut settled_snap = client.call("ui.markdown_snapshot", json!({ "session_id": session_id, "id": "sec-doc" }));
    while settled_snap["pending"].as_u64() != Some(0) && Instant::now() < deadline {
        if let Some(msg) = client.read_timeout(Duration::from_millis(200)) {
            client.dispatch(msg);
        }
        settled_snap = client.call("ui.markdown_snapshot", json!({ "session_id": session_id, "id": "sec-doc" }));
    }
    assert_eq!(settled_snap["pending"], 0, "{settled_snap}");
    let snap_str = serde_json::to_string(&settled_snap).unwrap();
    assert!(!snap_str.contains(SECRET), "secret leaked in ui.markdown_snapshot: {snap_str}");

    let notes_str = serde_json::to_string(&*notifications.borrow()).unwrap();
    assert!(!notifications.borrow().is_empty(), "expected ui.markdown_changed notification");
    assert!(!notes_str.contains(SECRET), "secret leaked in ui.markdown_changed notification: {notes_str}");

    let transformed = client.call("ui.transform_markdown", json!({ "text": format!("in {SECRET}") }));
    let transformed_str = serde_json::to_string(&transformed).unwrap();
    assert!(!transformed_str.contains(SECRET), "secret leaked in ui.transform_markdown: {transformed_str}");

    client.shutdown_and_wait();
}

#[test]
fn rpc_omitted_viewport_skips_artifact_presenter_and_path_image_falls_back_gracefully() {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let plugins_dir = home.join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("fallback-fixture.lua"),
        "return { name = 'fallback-fixture', inject = { 'ui' }, apply = function(ctx)\n\
            ctx.ui:markdown_presenter('artonly', {\n\
                requires_artifact_images = true,\n\
                render = function() return mare.ui.Code('should-not-run', 'text') end,\n\
            })\n\
            ctx.ui:markdown_presenter('localpath', {\n\
                render = function() return mare.ui.image({ path = '/tmp/non-transferable.png' }) end,\n\
            })\n\
        end }\n",
    )
    .unwrap();

    let env = BTreeMap::from([("MARE_HOME".to_string(), home.display().to_string())]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--no-session", "--yolo", "--model", "faux/echo"], &env, &work);
    let notifications: Rc<RefCell<Vec<Value>>> = Rc::new(RefCell::new(Vec::new()));
    let notes_clone = notifications.clone();
    client.on_method = Some(Box::new(move |_, msg| {
        if msg.get("method").and_then(Value::as_str) == Some("ui.markdown_changed") {
            notes_clone.borrow_mut().push(msg["params"].clone());
            return true;
        }
        false
    }));

    let init = client.call("initialize", json!({ "protocolVersion": "2.0" }));
    let session_id = init["session_id"].as_str().unwrap().to_string();

    // 1. Omitted viewport must NOT claim supports_artifact_images on RPC, and image-capable
    // viewports that omit supports_artifact_images skip `requires_artifact_images` presenters.
    let omitted_doc = client
        .call("ui.markdown_document", json!({ "session_id": session_id, "id": "omitted-doc", "source": "plain" }));
    assert_eq!(omitted_doc["supports_artifact_images"], false, "{omitted_doc}");

    let art_doc = client.call(
        "ui.markdown_document",
        json!({
            "session_id": session_id,
            "id": "art-doc",
            "source": "```artonly\nx\n```",
            "viewport": { "supports_images": true }
        }),
    );
    assert_eq!(art_doc["supports_artifact_images"], false, "{art_doc}");
    assert_eq!(art_doc["pending"], 0, "{art_doc}");
    assert_eq!(art_doc["enhanced"], false, "{art_doc}");
    assert!(
        art_doc["diagnostic"].as_str().is_some_and(|d| d.contains("artifact images")),
        "expected artifact diagnostic: {art_doc}"
    );

    // 2. Non-transferable local path image must fall back cleanly to source + diagnostic and still notify.
    client.call(
        "ui.markdown_document",
        json!({
            "session_id": session_id,
            "id": "path-doc",
            "source": "```localpath\nkeep-source\n```",
            "viewport": { "supports_images": true }
        }),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !notifications.borrow().iter().any(|n| n["id"] == "path-doc" && n["pending"] == 0)
        && Instant::now() < deadline
    {
        if let Some(msg) = client.read_timeout(Duration::from_millis(200)) {
            client.dispatch(msg);
        }
    }
    let path_note = notifications
        .borrow()
        .iter()
        .find(|n| n["id"] == "path-doc" && n["pending"] == 0)
        .cloned()
        .expect("expected settled ui.markdown_changed notification even when node_to_wire falls back");
    assert_eq!(path_note["source"], "```localpath\nkeep-source\n```");
    assert_eq!(path_note["node"]["blocks"], json!([]));
    assert!(path_note["diagnostic"].is_string(), "{path_note}");

    client.shutdown_and_wait();
}
