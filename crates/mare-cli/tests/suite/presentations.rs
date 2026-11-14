//! Generic presentation lifecycle via public services and native parser/descriptor bindings.
//! No frontend capabilities or mode are replaced; these are headless service tests.
use crate::common::*;

#[tokio::test]
async fn owned_fenced_presenters_snapshot_deduplicate_and_restore_on_dispose() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let provider = mare_kernel::root_ctx(&h.kernel).unwrap();
        let provider_id = provider.borrow::<mare_kernel::Ctx>().unwrap().id;
        global(&h, "P", provider);
        global(&h, "D", mare_kernel::root_ctx(&h.kernel).unwrap());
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
            low = C.ui:markdown_presenter("draw", {render=function(r) return mare.ui.Code("lower:"..r.source,"text") end})
            renders, shared = 0, mare.ui.Code("upper", "text")
            P.ui:markdown_presenter("DRAW", {render=function(r)
                assert(r.session_id and r.session_generation and r.width > 0)
                assert(r.language == "draw" and r.phase == "closed")
                renders = renders + 1
                last_theme = r.theme
                return shared
            end})
            local _, first = C.ui:markdown_document("same-id", source, {on_update=watch_doc()})
            C.ui:markdown_document("same-id", source.."\ntrailing", {on_update=watch_doc()})
            local current = doc_wait(C, "same-id")
            assert(renders == 2, "unchanged occurrences must retain their work")
            assert(#current.node.blocks == 2 and current.node.blocks[1].start ~= current.node.blocks[2].start)
            shared.code = "mutated after delivery"
            assert(C.ui:markdown_snapshot("same-id").node.blocks[1].node.code == "upper")
            C.ui:markdown_document("same-id", "```draw\nother\n```", {base_node=mare.ui.Indent("x ", mare.ui.Markdown("```draw\nother\n```")), on_update=watch_doc()})
            assert(doc_wait(C,"same-id").node.type == "indent")
            D.ui:markdown_document("same-id", "```draw\nindependent owner\n```", {replay=true, on_update=watch_doc()})
            assert(doc_wait(D,"same-id").source:find("independent owner",1,true))
            assert(C.ui:markdown_snapshot("same-id").source:find("other",1,true))

            local shared_image = mare.ui.image({bytes=mare.crypto.base64_decode("iVBORw0KGgoAAAANSUhEUgAAACAAAAAQCAYAAAB3AH1ZAAAAJElEQVR4nGOQ23Lp/0BihlEHjDpg1AGjDhh1wKgDRh0w0A4AALXQRkwBCanJAAAAAElFTkSuQmCC")})
            local original_image_id = shared_image.image_id
            C.ui:markdown_presenter("cached-image",{render=function() return shared_image end})
            C.ui:markdown_document("cached-images","```cached-image\nx\n```\n\n```cached-image\nx\n```",{viewport={supports_images=true}, on_update=watch_doc()})
            local cached = doc_wait(C,"cached-images").node.blocks
            assert(cached[1].node.image_id ~= cached[2].node.image_id)
            assert(shared_image.image_id == original_image_id, "provider cache must not be mutated")
            assert(C.ui:markdown_snapshot("cached-images").node.blocks[1].node.image_id == cached[1].node.image_id)

            local png_bytes = mare.crypto.base64_decode("iVBORw0KGgoAAAANSUhEUgAAACAAAAAQCAYAAAB3AH1ZAAAAJElEQVR4nGOQ23Lp/0BihlEHjDpg1AGjDhh1wKgDRh0w0A4AALXQRkwBCanJAAAAAElFTkSuQmCC")
            C.ui:markdown_presenter("dual-zoom", {render=function()
                return {
                    compact = mare.ui.image({bytes=png_bytes, max_rows=10, max_cols=40}),
                    expanded = mare.ui.image({bytes=png_bytes, max_rows=120, max_cols=80}),
                }
            end})
            C.ui:markdown_document("dual-zoom-doc", "```dual-zoom\nzoom\n```", {viewport={supports_images=true}, on_update=watch_doc()})
            local dual = doc_wait(C, "dual-zoom-doc")
            assert(dual.node.blocks[1].node.max_rows == 10)
            assert(dual.expanded_node.blocks[1].node.items[1].max_rows == 120)
            assert(dual.expanded_node.blocks[1].node.items[2].type == "code")
            local before_theme = C.ui:markdown_snapshot("same-id").revision
            C.theme:select("light")
            local themed = doc_wait(C,"same-id", before_theme + 1)
            assert(last_theme.active == "light" and last_theme.code_background)
            local stable_revision = themed.revision
            C:emit("ui/reflow", {rows=0})
            assert(C.ui:markdown_snapshot("same-id").revision == stable_revision, "unchanged reflow must not loop")
            mare.ui.style("MareCodeBlock", {bg="#123456"})
            C:emit("ui/reflow", {rows=0})
            assert(doc_wait(C,"same-id", stable_revision + 1).revision > stable_revision and last_theme.code_background == "#123456")
            assert(not pcall(function() C.ui:markdown_document("bad", "x", {viewport={width=0}}) end))
            assert(not pcall(function() C.ui:markdown_document("bad", "x", {surprise=true}) end))
            local before_invalid = C.ui:markdown_snapshot("same-id")
            assert(not pcall(function() C.ui:markdown_document("same-id", "must not publish", {base_node=function()end}) end))
            local after_invalid = C.ui:markdown_snapshot("same-id")
            assert(before_invalid.source == after_invalid.source and before_invalid.revision == after_invalid.revision)
            C_REV_BEFORE_DISPOSE = after_invalid.revision
            D_REV_BEFORE_DISPOSE = D.ui:markdown_snapshot("same-id").revision
        "##).await;
        h.kernel.dispose_ctx(provider_id).await;
        let restored: bool = eval(&h, r##"
            local current = doc_wait(C,"same-id", C_REV_BEFORE_DISPOSE + 1)
            assert(current.node.child.type == "presented_markdown")
            assert(current.node.child.blocks[1].node.code:find("lower:",1,true))
            assert(doc_wait(D,"same-id", D_REV_BEFORE_DISPOSE + 1).node.blocks[1].node.code:find("lower:",1,true))
            low()
            assert(#C.ui:markdown_snapshot("same-id").node.child.blocks == 0)
            assert(C.ui:markdown_forget("same-id"))
            assert(not C.ui:markdown_snapshot("same-id"))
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
        let h = env.host().no_session().build().await;
        expose(&h);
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
                    local value = C.ui:markdown_snapshot(id)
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
            C.ui:markdown_presenter("delayed", {render=function(r)
                if r.source:find("old",1,true) then
                    old_token = r.cancel
                    entered_tx:send(true)
                    release_rx:recv()
                    done_tx:send(true)
                end
                return mare.ui.Code(r.source,"text")
            end})
            C.ui:markdown_document("edit", "```delayed\nold\n```", {on_update=watch_doc()})
            assert(entered_rx:recv())
            C.ui:markdown_document("edit", "```delayed\nnew\n```", {on_update=watch_doc()})
            assert(old_token:is_cancelled())
            assert(wait("edit").node.blocks[1].node.code == "new\n")
            release_tx:send(true)
            assert(done_rx:recv())
            assert(wait("edit").node.blocks[1].node.code == "new\n")
            C.ui:markdown_document("cancel", "```delayed\nold\n```", {on_update=watch_doc()})
            assert(entered_rx:recv())
            assert(C.ui:markdown_cancel("cancel"))
            C:emit("ui/presentation-invalidate", {})
            release_tx:send(true)
            assert(done_rx:recv())
            local cancelled = wait("cancel")
            assert(cancelled.pending == 0 and not cancelled.enhanced and #cancelled.node.blocks == 0)
            C.ui:markdown_presenter("markdown-image", {render=function() return mare.ui.Markdown("![local](/not-read)") end})
            C.ui:markdown_document("markdown-image", "```markdown-image\ncomplete source\n```", {on_update=watch_doc()})
            assert(not wait("markdown-image").enhanced)
            local timeout_tx, timeout_rx = mare.task.channel()
            C.ui:markdown_presenter("invalid", {render=function() return {type="unknown"} end})
            C.ui:markdown_presenter("errors", {render=function() error("renderer failure") end})
            C.ui:markdown_presenter("timeout", {timeout_ms=5,render=function(r)
                timeout_rx:recv()
                return mare.ui.Code("late", "text")
            end})
            for _, language in ipairs({"invalid","errors","timeout"}) do
                local source = "```"..language.."\ncomplete source\n```"
                C.ui:markdown_document(language,source,{on_update=watch_doc()})
                local result = wait(language)
                assert(result.source == source and not result.enhanced and #result.node.blocks == 0)
            end
            timeout_tx:send(true)
            local old_generation = C.ui:markdown_snapshot("edit").generation
            local late_updates = 0
            C.ui:markdown_document("old-session", "```delayed\nold\n```", {on_update=function() late_updates=late_updates+1 end})
            assert(entered_rx:recv())
            C.session:new()
            assert(old_token:is_cancelled())
            release_tx:send(true)
            assert(done_rx:recv())
            assert(C.ui:markdown_snapshot("edit") == nil and C.ui:markdown_snapshot("old-session") == nil and late_updates == 0)
            C.ui:markdown_document("new-session", "```delayed\nnew\n```", {on_update=watch_doc()})
            assert(wait("new-session").generation > old_generation)
        "##,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[test]
fn real_rpc_frontend_consumes_native_positions_and_png_descriptions() {
    python_helper("presentation_client.py");
}

#[cfg(unix)]
#[test]
fn actual_pty_graphics_late_updates_replay_resize_cancel_and_source() {
    python_helper("presentation_pty.py");
}
