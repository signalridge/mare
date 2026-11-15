//! Session switching, generation barriers, and provider reload isolation.

use super::*;

#[tokio::test]
async fn switching_rejects_an_inflight_agent_persistence_write() {
    local(async {
        let env = TestEnv::new().await;
        let target = env.write_session("inflight-target.jsonl", &[msg("t1", None, "user", "TARGET")]);
        let target_before = std::fs::read(&target).unwrap();
        let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
        expose(&h);
        h.prompt("OPEN-OLD", json!({})).await.unwrap();
        let (old_id, old_path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
        global(&h, "TARGET", target.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            PERSIST_WAITING, RELEASE_PERSIST = false, false
            C:on('agent/persist', function(e)
                if e.message.content[1].text == 'OLD-LATE' then
                    PERSIST_WAITING = true
                    while not RELEASE_PERSIST do mare.task.sleep(10) end
                end
            end, {priority=1000})
        "#,
        )
        .await;
        let worker = h.clone();
        let writing = tokio::task::spawn_local(async move {
            exec(&worker, "A:append(nil, {role='user', content={{type='text',text='OLD-LATE'}}})").await;
        });
        wait_until(5, "persistence dispatch", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return PERSIST_WAITING").await }
        })
        .await;
        let (ok, error): (bool, String) =
            eval(&h, "local ok, e = pcall(S.load, S, nil, TARGET); return ok, tostring(e)").await;
        exec(&h, "RELEASE_PERSIST = true").await;
        writing.await.unwrap();
        assert!(!ok && error.contains("persist"), "{error}");
        assert_eq!(eval::<String>(&h, "return S:info(nil).id").await, old_id);
        assert!(std::fs::read_to_string(&old_path).unwrap().contains("OLD-LATE"));
        assert_eq!(std::fs::read(&target).unwrap(), target_before);
        assert!(eval::<String>(&h, "return mare.json.encode(A:messages(nil))").await.contains("OLD-LATE"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn session_reload_during_persistence_never_moves_an_old_message() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
        expose(&h);
        h.prompt("OPEN-OLD", json!({})).await.unwrap();
        let old_path: String = eval(&h, "return S:info(nil).path").await;
        exec(
            &h,
            r#"
            PERSIST_WAITING, RELEASE_PERSIST = false, false
            C:on('agent/persist', function(e)
                if e.message.content[1].text == 'OLD-LATE' then
                    PERSIST_WAITING = true
                    while not RELEASE_PERSIST do mare.task.sleep(10) end
                end
            end, {priority=1000})
        "#,
        )
        .await;
        let worker = h.clone();
        let writing = tokio::task::spawn_local(async move {
            eval::<(bool, String)>(
                &worker,
                r#"
                local ok, err = A:append(nil, {role='user', content={{type='text',text='OLD-LATE'}}})
                return ok ~= nil, tostring(err)
            "#,
            )
            .await
        });
        wait_until(5, "persistence dispatch", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return PERSIST_WAITING").await }
        })
        .await;
        h.kernel.reload(Some("session")).await.unwrap();
        global(&h, "NEW_S", h.service_table("session").unwrap());
        exec(&h, "assert(NEW_S:record(nil, 'probe', {}, {persist=true})); RELEASE_PERSIST = true").await;
        let new_path: String = eval(&h, "return NEW_S:info(nil).path").await;
        let (ok, error) = writing.await.unwrap();
        assert!(!ok && error.contains("session changed"), "{error}");
        assert!(!std::fs::read_to_string(&old_path).unwrap().contains("OLD-LATE"));
        assert!(!std::fs::read_to_string(&new_path).unwrap().contains("OLD-LATE"));
        assert!(!eval::<String>(&h, "return mare.json.encode(A:messages(nil))").await.contains("OLD-LATE"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn session_recorder_refuses_records_from_another_generation() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
        expose(&h);
        h.prompt("OPEN-OLD", json!({})).await.unwrap();
        let old_path: String = eval(&h, "return S:info(nil).path").await;
        let before = std::fs::read(&old_path).unwrap();
        let errors: String = eval(&h, r#"
            local info = S:info(nil)
            local owner = {id=info.id, generation='other-generation'}
            local errors = {}
            for _, event in ipairs({'agent/persist','agent/tool-state','agent/request','agent/request-end','agent/request-aborted'}) do
                C:on(event, function(e) e._session_owner = nil end, {priority=1000, once=true})
                local r = C:bail(event, {_session_owner=owner, message={role='user',content={}}, call_id='x', state='started', request_id='r'})
                errors[#errors + 1] = tostring(r and r.error)
            end
            return table.concat(errors, '\n')
        "#).await;
        assert_eq!(errors.matches("session changed before").count(), 5, "{errors}");
        assert_eq!(std::fs::read(&old_path).unwrap(), before);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn cancelled_persistence_releases_the_switch_barrier() {
    local(async {
        let env = TestEnv::new().await;
        let target = env.write_session("cancelled-persist-target.jsonl", &[msg("t1", None, "user", "TARGET")]);
        let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
        expose(&h);
        h.prompt("OPEN-OLD", json!({})).await.unwrap();
        global(&h, "TARGET", target.to_string_lossy().to_string());
        let (finished, waiting, loaded, error): (bool, bool, bool, String) = eval(
            &h,
            r#"
            local waiting = false
            C:on('agent/persist', function(e)
                if e.message.content[1].text == 'CANCEL' then waiting = true; mare.task.sleep(1000) end
            end, {priority=1000})
            local finished = mare.task.timeout(40, function()
                A:append(nil, {role='user', content={{type='text',text='CANCEL'}}})
            end)
            local ok, err = pcall(S.load, S, nil, TARGET)
            return finished, waiting, ok, tostring(err)
        "#,
        )
        .await;
        assert!(!finished && waiting && loaded, "{error}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_failed_old_session_record_cannot_be_replayed_into_a_new_session() {
    local(async {
        let env = TestEnv::new().await;
        let target = env.write_session("pending-target.jsonl", &[msg("t1", None, "user", "TARGET")]);
        let target_before = std::fs::read(&target).unwrap();
        let h = env.host().faux(json!([{ "text": "OLD" }, { "text": "RECOVERED" }])).build().await;
        expose(&h);
        h.prompt("OPEN-OLD", json!({})).await.unwrap();
        let (old_id, old_path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
        global(&h, "TARGET", target.to_string_lossy().to_string());
        exec(&h, r#"
            FAIL_OLD = true
            C:on('agent/persist', function() if FAIL_OLD then return {error='old disk failure'} end end, {priority=1000})
        "#).await;
        h.prompt("OLD-QUEUED", json!({})).await.unwrap();
        let (ok, err): (bool, String) = eval(&h, "local ok, err = pcall(S.load, S, nil, TARGET); return ok, tostring(err)").await;
        assert!(!ok && err.contains("persist"), "{err}");
        assert_eq!(eval::<String>(&h, "return S:info(nil).id").await, old_id);
        assert_eq!(std::fs::read(&target).unwrap(), target_before);
        exec(&h, "FAIL_OLD = false").await;
        h.prompt("RECOVER-OLD", json!({})).await.unwrap();
        let old = std::fs::read_to_string(&old_path).unwrap();
        assert!(old.contains("OLD-QUEUED"), "{old}");
        assert!(!std::fs::read_to_string(&target).unwrap().contains("OLD-QUEUED"));
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn pending_records_refuse_replay_after_session_provider_reload() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "OLD" }, { "text": "NEW" }])).build().await;
        expose(&h);
        h.prompt("OPEN-OLD", json!({})).await.unwrap();
        let (old_id, old_path, old_generation): (String, String, String) =
            eval(&h, "local i = S:info(nil); return i.id, i.path, i.generation").await;
        exec(&h, r#"
            FAIL_OLD = true
            C:on('agent/persist', function() if FAIL_OLD then return {error='old disk failure'} end end, {priority=1000})
        "#).await;
        h.prompt("OLD-QUEUED", json!({})).await.unwrap();
        h.kernel.reload(Some("session")).await.unwrap();
        let old_after_reload = std::fs::read(&old_path).unwrap();
        global(&h, "NEW_S", h.service_table("session").unwrap());
        let new_generation: String = eval(&h, "return NEW_S:info(nil).generation").await;
        assert_ne!(old_generation, new_generation);
        exec(&h, "FAIL_OLD = false; assert(NEW_S:record(nil, 'probe', {}, {persist=true}))").await;
        let new_path: String = eval(&h, "return NEW_S:info(nil).path").await;
        global(&h, "OLD_ID", old_id);
        exec(&h, r#"
            local generation = NEW_S:info(nil).generation
            local replacement = setmetatable({info=function() return {id=OLD_ID, generation=generation} end}, {__index=NEW_S})
            C:provide('session', replacement)
        "#).await;
        h.prompt("NEXT", json!({})).await.unwrap();
        let error: String = eval(&h, "return tostring(A:persist_error(nil))").await;
        assert!(error.contains("different session generation"), "{error}");
        assert!(!std::fs::read_to_string(&new_path).unwrap().contains("OLD-QUEUED"));
        assert_eq!(std::fs::read(&old_path).unwrap(), old_after_reload);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn tool_context_cannot_begin_or_publish_a_session_switch() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (ok, err, adopting, adopt_err, sync_ok, sync_err, unchanged): (
            bool,
            String,
            bool,
            String,
            bool,
            String,
            bool,
        ) = eval(
            &h,
            r#"
            local id = S:info(nil).id
            local ok, err, adopting, adopt_err, sync_ok, sync_err = mare.exec.run({tool="probe"}, function()
                local ok, err = pcall(S.new, S, nil)
                local aok, aerr = pcall(A.adopt_session, A, nil, {id="forged", messages={}})
                local sok, serr = pcall(mare.task.call_sync, function() return S:new(nil) end)
                return ok, tostring(err), aok, tostring(aerr), sok, tostring(serr)
            end)
            return ok, err, adopting, adopt_err, sync_ok, sync_err, S:info(nil).id == id
        "#,
        )
        .await;
        assert!(!ok && err.contains("inside a tool"), "{err}");
        assert!(!adopting && adopt_err.contains("inside a tool"), "{adopt_err}");
        assert!(!sync_ok && sync_err.contains("inside a tool"), "{sync_err}");
        assert!(unchanged);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn tool_record_cannot_cross_a_reload_of_the_same_session() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "OLD" }])).build().await;
        expose(&h);
        h.prompt("OPEN-OLD", json!({})).await.unwrap();
        let (same_id, generation_changed, accepted, error, count): (bool, bool, bool, String, i64) = eval(&h, r#"
          local before = S:info(nil)
          local ready_tx, ready_rx = mare.task.channel()
          local release_tx, release_rx = mare.task.channel()
          local done_tx, done_rx = mare.task.channel()
          assert(C:bail('agent/tool-state', {call_id='probe', name='probe', state='started', durable=true}) == true)
          local channel = mare.task.channel
          mare.task.channel = function(...)
            if mare.exec.current() then
              mare.task.channel = channel
              ready_tx:send(true)
              release_rx:recv()
            end
            return channel(...)
          end
          mare.task.spawn(function()
            local ok, value, err = pcall(mare.exec.run, {tool='probe', call_id='probe'}, function()
              return S:record(nil, 'generation-probe', {value='old'}, {persist=true})
            end)
            done_tx:send({ok=ok, value=value, err=err})
          end)
          ready_rx:recv()
          S:load(nil, before.path)
          local after = S:info(nil)
          release_tx:send(true)
          local result = done_rx:recv()
          return before.id == after.id, before.generation ~= after.generation,
            result.ok and result.value == true, tostring(result.err or result.value), #S:records(nil, 'generation-probe')
        "#).await;
        assert!(same_id && generation_changed);
        assert!(!accepted && error.contains("originating session changed"), "{error}");
        assert_eq!(count, 0);
        h.shutdown().await;
    }).await
}
