use super::*;

/// Real children with the same label start in the reverse order of their transcript files.
/// Manual transcripts stay separate; each approval follows its host-owned transcript.
#[tokio::test]
async fn same_named_children_keep_their_transcript_and_approval_identity() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env
            .host()
            .faux(write_script("identity.txt"))
            .config(json!({ "plugins": { "permissions": { "enabled": true } } }))
            .args(json!({ "permission": "auto" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let seen: String = eval(
            &h,
            r#"
            local ctx = { session = {
              info = function() return S:info() end,
              children = function() return S:children() end,
            } }
            function ctx:on(n, f) C.cordis:on(n, f) end
            local store = require("agents.store")(ctx, ctx)
            local one = S:child({run_id="r1", seq=1, label="same"})
            local two = S:child({run_id="r1", seq=2, label="same"})
            local seen = {}
            C.cordis:get("policy"):voter("tool/approval", function(call)
              local snap = store.snapshot()
              local origin = call.origin
              assert(origin.parent_session == S:info().id)
              for _, m in ipairs(snap.members) do
                if m.waiting == 0 then
                  assert(m.live_id == origin.id and m.path and not m.unassociated)
                  assert(m.child_session_id == origin.child_session_id)
                  seen[#seen+1] = origin.task .. ":bound"
                end
              end
              return {decision="deny"}
            end)
            local b = mare.subagent.spawn({prompt="two", label="same", run_id="r1", seq=2,
                cwd=CWD, no_session=true, permission="read-only"})
            local a = mare.subagent.spawn({prompt="one", label="same", run_id="r1", seq=1,
                cwd=CWD, no_session=true, permission="read-only"})
            a:wait() b:wait()
            one.close() two.close()
            table.sort(seen)
            return table.concat(seen, ",")
        "#,
        )
        .await;
        assert_eq!(seen, "one:bound,two:bound");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn approval_without_identity_is_shown_separately_and_cleared_by_request_id() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", json!([])).await;
        exec(
            &h,
            r#"
            local ctx = {}
            function ctx:on(n, f) C.cordis:on(n, f) end
            local store = require("agents.store")(ctx, ctx)
            C.cordis:get("bus"):emit("subagent/started", {id=1, label="same"})
            C.cordis:get("bus"):emit("agent/child-approval", {origin={label="same", run_id="r1"}, request_id=10})
            local snap = store.snapshot()
            assert(#snap.members == 2 and snap.waiting == 1)
            assert(snap.members[1].waiting == nil)
            assert(snap.members[2].waiting == 0 and snap.members[2].unassociated)
            C.cordis:get("bus"):emit("pipeline/approval-decided", {child_approval_id=11, call={id="same-call", origin={label="same"}}})
            assert(store.snapshot().waiting == 1)
            C.cordis:get("bus"):emit("pipeline/approval-decided", {child_approval_id=10, call={id="same-call", origin={label="same"}}})
            assert(store.snapshot().waiting == 0)
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn duplicate_workflow_coordinates_do_not_merge_or_assign_outcomes() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        exec(
            &h,
            r#"
            local ctx = {session = {
              info = function() return S:info() end,
              children = function() return S:children() end,
            }}
            function ctx:on(n, f) C.cordis:on(n, f) end
            local store = require("agents.store")(ctx, ctx)
            local one = S:child({run_id="r1", seq=1, label="one"})
            local two = S:child({run_id="r1", seq=1, label="two"})
            local three = S:child({run_id="r2", seq=1, label="one"})
            one.close() two.close() three.close()
            C.cordis:get("bus"):emit("workflow/agent-completed", {run_id="r1", seq=1, ok=false})
            local parent = S:info()
            C.cordis:get("bus"):emit("subagent/started", {id=20, label="one", run_id="r1", seq=1,
                child_session_id=one.id, parent_session=parent.id, parent_generation=parent.generation})
            C.cordis:get("bus"):emit("subagent/completed", {id=20, status="failed",
                parent_session=parent.id, parent_generation=parent.generation})
            local snap = store.snapshot()
            assert(#snap.members == 4)
            local keys = {}
            for _, m in ipairs(snap.members) do
              assert(not keys[m.key] and m.unassociated)
              keys[m.key] = true
              if m.path then assert(m.state == "done") else assert(m.state == "failed") end
            end
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn late_child_events_stay_with_the_session_that_started_them() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", json!([])).await;
        exec(
            &h,
            r#"
            local sid, gen = "old", "old-gen"
            local ctx = {session = {info = function() return {id=sid, generation=gen} end,
                                    children = function() return {} end}}
            function ctx:on(n, f) C.cordis:on(n, f) end
            local store = require("agents.store")(ctx, ctx)
            C.cordis:get("bus"):emit("subagent/started", {id=100, label="same", parent_session="old", parent_generation="old-gen"})
            sid, gen = "new", "new-gen"
            C.cordis:get("bus"):emit("subagent/started", {id=101, label="same", parent_session="new", parent_generation="new-gen"})
            C.cordis:get("bus"):emit("subagent/started", {id=102, label="same", parent_session="old", parent_generation="old-gen"})
            C.cordis:get("bus"):emit("subagent/completed", {id=100, status="failed"})
            C.cordis:get("bus"):emit("agent/child-approval", {origin={id=100, label="same", parent_session="old", parent_generation="old-gen"}, request_id=9})
            C.cordis:get("bus"):emit("agent/approval-queue", {pending={{id=102, label="same", parent_session="old", parent_generation="old-gen"}}})
            local snap = store.snapshot()
            assert(#snap.members == 1 and snap.members[1].live_id == 101)
            assert(snap.members[1].state == "running" and snap.waiting == 0)
            sid, gen = "old", "new-gen"
            assert(#store.snapshot().members == 0)
            gen = "old-gen"
            snap = store.snapshot()
            assert(#snap.members == 2 and snap.waiting == 2)
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

/// The host owns both transcripts and their bindings, even if callers repeat or forge metadata.
#[tokio::test]
async fn host_records_and_binds_same_named_concurrent_children() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env
            .host()
            .faux(write_script("bound.txt"))
            .config(json!({ "plugins": { "permissions": { "enabled": true } } }))
            .args(json!({ "permission": "auto" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let count: usize = eval(
            &h,
            r#"
            local ctx = {session = {info=function() return S:info() end,
                                    children=function() return S:children() end}}
            function ctx:on(n, f) C.cordis:on(n, f) end
            local store = require("agents.store")(ctx, ctx)
            local seen = {}
            assert(S:info().path == nil)
            C.cordis:get("policy"):voter("tool/approval", function(call)
              local origin = call.origin
              assert(origin.child_session_id and origin.child_session_id ~= "forged")
              for _, m in ipairs(store.snapshot().members) do
                if m.waiting == 0 then
                  assert(m.path and not m.unassociated and m.live_id == origin.id)
                  assert(m.child_session_id == origin.child_session_id)
                  seen[origin.child_session_id] = true
                end
              end
              return {decision="deny"}
            end)
            local a = mare.subagent.spawn({prompt="first", label="same", run_id="repeat", seq=1,
                child_session_id="forged", cwd=CWD, no_session=true, permission="read-only"})
            local b = mare.subagent.spawn({prompt="second", label="same", run_id="repeat", seq=1,
                child_session_id="forged", cwd=CWD, no_session=true, permission="read-only"})
            assert(S:info().path ~= nil)
            a:wait() b:wait()
            local snap = store.snapshot()
            assert(#snap.members == 2)
            local n = 0
            for _, m in ipairs(snap.members) do
              assert(m.path and m.state == "done" and not m.unassociated)
              local entries = mare.store.read(m.path)
              assert(entries[1].id == m.child_session_id and #entries >= 4)
              if seen[m.child_session_id] then n = n + 1 end
            end
            return n
        "#,
        )
        .await;
        assert_eq!(count, 2);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn real_child_approval_and_end_do_not_cross_a_session_switch() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env
            .host()
            .faux(write_script("switch.txt"))
            .config(json!({ "plugins": { "permissions": { "enabled": true } } }))
            .args(json!({ "permission": "auto" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            local ctx = {session = {info=function() return S:info() end,
                                    children=function() return S:children() end}}
            function ctx:on(n, f) C.cordis:on(n, f) end
            local store = require("agents.store")(ctx, ctx)
            local awaiting, release = false, false
            C.cordis:get("policy"):voter("tool/approval", function()
              awaiting = true
              while not release do mare.task.sleep(10) end
              return {decision="deny"}
            end)
            local a = mare.subagent.spawn({prompt="old", label="same", cwd=CWD,
                no_session=true, permission="read-only"})
            local old = S:info()
            for _ = 1, 500 do if awaiting then break end mare.task.sleep(10) end
            assert(awaiting and store.snapshot().waiting == 1)
            S:create()
            local new = S:info()
            assert(new.id ~= old.id and new.generation ~= old.generation)
            assert(#store.snapshot().members == 0 and store.snapshot().waiting == 0)
            local deleted, err = mare.store.delete(old.path)
            assert(not deleted and err:find("already open"))
            S:load({ path = old.path })
            local resumed = S:info()
            assert(resumed.id == old.id and resumed.generation ~= old.generation)
            local snap = store.snapshot()
            assert(#snap.members == 1 and snap.members[1].unassociated and snap.waiting == 0)
            release = true
            a:wait()
            mare.task.sleep(20)
            snap = store.snapshot()
            assert(#snap.members == 1 and snap.members[1].unassociated and snap.waiting == 0)
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}
