//! Persistence: listeners, ephemeral agents, one write per entry and faults while writing.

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

/// Session-owned records emitted from a tool must reach the actual JSONL journal.
#[cfg(unix)]
#[tokio::test]
async fn tool_owned_cwd_and_background_job_records_are_persisted() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir(env.cwd.join("sub")).unwrap();
        let h = env.host().faux(json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": "cd sub" } }] },
            { "tool_calls": [{ "name": "bash", "arguments": { "command": "sleep 0.2", "run_in_background": true } }] },
            { "text": "done" }, { "text": "noted" }
        ])).build().await;
        expose(&h);
        global(&h, "S", h.service_table("session").unwrap());
        global(&h, "J", h.service_table("jobs").unwrap());
        h.prompt("change directory and run a background job", json!({})).await.unwrap();
        let path: String = eval(&h, "return S:info().path").await;
        wait_until(5, "the background job to finish", || {
            let h = h.clone();
            async move {
                eval::<bool>(&h, r#"local jobs = J:list() return #jobs > 0 and jobs[1].status ~= "running""#).await
            }
        })
        .await;
        wait_until(5, "the background job end record to be written", || {
            let path = path.clone();
            async move {
                std::fs::read_to_string(path).unwrap_or_default().lines().any(|line| {
                    serde_json::from_str::<Value>(line)
                        .is_ok_and(|entry| entry["kind"] == "job" && entry["data"]["event"] == "end")
                })
            }
        })
        .await;
        let text = std::fs::read_to_string(path).unwrap();
        let entries: Vec<Value> = text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
        assert!(entries.iter().any(|e| e["kind"] == "working-directory/change"), "cwd change was not saved: {text}");
        assert!(
            entries.iter().any(|e| e["kind"] == "job" && e["data"]["event"] == "start"),
            "job start was not saved: {text}"
        );
        assert!(
            entries.iter().any(|e| e["kind"] == "job" && e["data"]["event"] == "end"),
            "job end was not saved: {text}"
        );
        h.shutdown().await;
    })
    .await
}

/// The public child-session service can write its own journal from a confined tool without
/// giving that tool a general-purpose path out of the execution context.
#[tokio::test]
async fn child_session_from_tool_uses_the_host_writer_without_escaping_sandbox() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([
                { "tool_calls": [{ "name": "child_probe", "arguments": {} }] }, { "text": "done" }
            ]))
            .build()
            .await;
        expose(&h);
        global(&h, "S", h.service_table("session").unwrap());
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            mare.proc.sandbox.set_current("read-only")
            T:register(C, "child_probe", { description = "test", parameters = { type = "object", properties = {} },
              execute = function()
                local child = assert(S:child(C, { run_id = "safe", seq = 1, label = "test" }))
                CHILD_PATH = child.path
                child.append({ type = "message", message = { role = "assistant", content = "child record" } })
                child.close()
                local traversal = pcall(S.child, S, C, { run_id = "../escape" })
                local bad_kind = setmetatable({}, { __tostring = function()
                  pcall(mare.fs.write, CWD .. "/escaped-kind", "bad"); return "bad"
                end })
                local saved = S:record(bad_kind, {})
                assert(saved == nil, "record kind must not carry executable metamethods")
                local caller_tried = false
                local caller = setmetatable({}, { __index = function()
                  caller_tried = true
                  pcall(mare.fs.write, CWD .. "/escaped", "bad")
                  return function() end
                end })
                local other = assert(S:child(caller, { run_id = "safe", seq = 2, label = "caller" }))
                other.close()
                assert(caller_tried, "the sandboxed caller metamethod was exercised")
                return tostring(traversal)
              end })"#,
        )
        .await;
        h.prompt("create a child record", json!({})).await.unwrap();
        let (path, results): (String, String) = eval(&h, "return CHILD_PATH, mare.json.encode(A:messages(nil))").await;
        let contents = std::fs::read_to_string(path).unwrap();
        assert!(contents.contains("child record") && contents.contains("closed"), "{contents}");
        assert!(results.contains("false"), "traversal should be refused: {results}");
        assert!(!env.cwd.join("escaped").exists(), "a caller metamethod ran without the tool sandbox");
        assert!(!env.cwd.join("escaped-kind").exists(), "a record kind metamethod escaped the tool sandbox");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn persistent_agent_refuses_tools_without_a_persistence_listener() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "unsafe.txt", "content": "changed" } }] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).config(json!({ "plugins": { "session": { "enabled": false } } })).build().await;
        global(&h, "A", h.service_table("agent").unwrap());
        h.prompt("write the file", json!({})).await.unwrap();
        let results = tool_results(&h).await;
        assert!(!env.cwd.join("unsafe.txt").exists(), "an unlogged write ran: {results}");
        assert!(results.contains("persist") || results.contains("session"), "{results}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn explicitly_ephemeral_agent_can_run_without_a_persistence_listener() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "ephemeral.txt", "content": "changed" } }] },
            { "text": "done" }
        ]);
        let h = env
            .host()
            .faux(script)
            .config(json!({ "plugins": { "session": { "enabled": false } } }))
            .no_session()
            .build()
            .await;
        h.prompt("write the file", json!({})).await.unwrap();
        assert_eq!(std::fs::read_to_string(env.cwd.join("ephemeral.txt")).unwrap(), "changed");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn third_party_persistence_listeners_can_acknowledge_agent_records() {
    local(async {
        let env = TestEnv::new().await;
        let plugin = env.config_dir().join("plugins/persistence-probe");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("init.lua"),
            r#"return { name = 'persistence-probe', apply = function(ctx)
                 mare._probe_records = {}
                 for _, event in ipairs({ 'agent/persist', 'agent/tool-state', 'agent/request',
                                           'agent/request-end', 'agent/request-aborted' }) do
                   ctx:on(event, function(record)
                     mare._probe_records[#mare._probe_records + 1] = { event = event, state = record.state }
                     return true
                   end)
                 end
               end }"#,
        )
        .unwrap();
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "custom.txt", "content": "changed" } }] },
            { "text": "done" }
        ]);
        let h = env
            .host()
            .faux(script)
            .config(json!({ "plugins": { "session": { "enabled": false } } }))
            .user_plugins()
            .build()
            .await;
        h.prompt("write the file", json!({})).await.unwrap();
        assert_eq!(std::fs::read_to_string(env.cwd.join("custom.txt")).unwrap(), "changed");
        let states: String = eval(
            &h,
            r#"local out = {}
               for _, record in ipairs(mare._probe_records) do
                 if record.event == 'agent/tool-state' then out[#out + 1] = record.state end
               end
               return table.concat(out, ',')"#,
        )
        .await;
        assert_eq!(states, "prepared,started,completed");
        // The probe intentionally acknowledges in memory: the host cannot verify that an
        // arbitrary third-party listener actually made its acknowledgement durable.
        h.shutdown().await;
    })
    .await
}

/// SPEC §3.6: the host, not a Lua return value, decides that a call's start is durable. A
/// replaced loop whose `on_state` claims success without writing is refused by
/// `mare.exec.run` while the session journal is open; an ack minted by an fsynced journal
/// write admits the call exactly once.
#[tokio::test]
async fn the_host_refuses_a_tool_whose_start_was_never_made_durable() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        h.prompt("open the session journal", json!({})).await.unwrap();
        expose(&h);
        let (code, text, raw, other_ok, other_err, still, runs, again): (String, String, String, bool, String, String, i64, String) = eval(
            &h,
            r#"local res = T:execute(nil, { id = "rogue-1", name = "write",
                   arguments = { path = "rogue.txt", content = "x" } },
                 { on_state = function() return true end }) -- claims durable, writes nothing
               local runs = 0
               local function body() runs = runs + 1 end
               local _, raw = pcall(mare.exec.run, { tool = "probe", call_id = "raw-1" }, body)
               local f = mare.store.open(mare.paths.state .. "/probe-journal.jsonl")
               local other_ok, other_err = pcall(f.append, f,
                 { type = "tool_state", call_id = "raw-1", state = "started" }, { ack = "raw-1" })
               local _, still = pcall(mare.exec.run, { tool = "probe", call_id = "raw-1" }, body)
               assert(C:bail("agent/tool-state", { call_id = "raw-1", name = "probe", state = "started" }) == true)
               mare.exec.run({ tool = "probe", call_id = "raw-1" }, body)
               local _, again = pcall(mare.exec.run, { tool = "probe", call_id = "raw-1" }, body)
               -- many calls of one response, every start acked before any runs: none is lost
               for i = 1, 300 do
                 assert(C:bail("agent/tool-state", { call_id = "p" .. i, name = "probe", state = "started" }) == true)
               end
               for i = 1, 300 do mare.exec.run({ tool = "probe", call_id = "p" .. i }, body) end
               f:close()
               return tostring(res.error_code), tostring(res.content), tostring(raw), other_ok, tostring(other_err), tostring(still), runs, tostring(again)"#,
        )
        .await;
        assert!(!env.cwd.join("rogue.txt").exists(), "a call without a durable start ran");
        assert_eq!(code, "persist_failed");
        assert!(text.contains("call rogue-1 has no durable start record"), "{text}");
        assert!(raw.contains("EXEC_NOT_DURABLE"), "{raw}");
        assert!(!other_ok && other_err.contains("active session journal"), "{other_err}");
        assert!(still.contains("EXEC_NOT_DURABLE"), "the other journal admitted the call: {still}");
        assert_eq!(runs, 301, "each acked start admits its call once, however many wait");
        assert!(again.contains("EXEC_NOT_DURABLE"), "an ack is single-use: {again}");
        h.shutdown().await;
    })
    .await
}

/// Acks belong to one active journal and cannot survive switching or closing it.
#[tokio::test]
async fn acknowledgements_do_not_cross_journals_or_session_switches() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().config(json!({ "plugins": { "session": { "enabled": false } } })).build().await;
        let (wrong, old_ack, no_active, aux_ack, aux_activate, runs): (String, String, String, String, String, i64) = eval(
            &h,
            r#"local dir = mare.paths.state
               local a = mare.store.open(dir .. "/gate-a.jsonl")
               local b = mare.store.open(dir .. "/gate-b.jsonl")
               local aux = mare.store.open(dir .. "/gate-aux.jsonl", { auxiliary = true })
               for _, f in ipairs({ a, b, aux }) do
                 f:append({ type = "session", version = 2, id = "gate" })
               end
               local function start(f, id)
                 return f:append({ type = "tool_state", state = "started", call_id = id }, { ack = id })
               end
               local _, wrong = pcall(start, b, "one")
               local _, aux_ack = pcall(start, aux, "aux")
               local _, aux_activate = pcall(aux.activate, aux)
               start(a, "one")
               b:activate()
               local runs = 0
               local function body() runs = runs + 1 end
               local _, old_ack = pcall(mare.exec.run, { tool = "probe", call_id = "one" }, body)
               start(b, "one")
               mare.exec.run({ tool = "probe", call_id = "one" }, body)
               b:close()
               local _, no_active = pcall(mare.exec.run, { tool = "probe", call_id = "other" }, body)
               a:activate()
               start(a, "two")
               mare.exec.run({ tool = "probe", call_id = "two" }, body)
               a:close()
               -- Auxiliary files alone do not gate an explicitly ephemeral session.
               mare.exec.run({ tool = "probe", call_id = "three" }, body)
               aux:close()
               return tostring(wrong), tostring(old_ack), tostring(no_active), tostring(aux_ack), tostring(aux_activate), runs"#,
        )
        .await;
        assert!(wrong.contains("active session journal"), "{wrong}");
        assert!(old_ack.contains("EXEC_NOT_DURABLE"), "{old_ack}");
        assert!(no_active.contains("no active session journal"), "{no_active}");
        assert!(aux_ack.contains("auxiliary"), "{aux_ack}");
        assert!(aux_activate.contains("auxiliary"), "{aux_activate}");
        assert_eq!(runs, 3);
        h.shutdown().await;
    })
    .await
}

/// A plugin cannot mint an execution acknowledgement with unrelated data or another call's start.
#[tokio::test]
async fn acknowledgement_requires_a_matching_started_record() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().config(json!({ "plugins": { "session": { "enabled": false } } })).build().await;
        let (errors, denied, before, after, runs): (String, String, i64, i64, i64) = eval(
            &h,
            r#"local path = mare.paths.state .. "/verified-start.jsonl"
               local f = mare.store.open(path)
               f:append({ type = "session", version = 2, id = "verified-start" })
               local invalid = {
                 { type = "message", state = "started", call_id = "bad" },
                 { type = "tool_state", state = "prepared", call_id = "bad" },
                 { type = "tool_state", state = "started", call_id = "another" },
                 { type = "tool_state", state = "started" },
               }
               local errors = {}
               for _, entry in ipairs(invalid) do
                 local ok, err = pcall(f.append, f, entry, { ack = "bad" })
                 assert(not ok)
                 errors[#errors + 1] = tostring(err)
               end
               local ok, err = pcall(f.append_batch, f, invalid, { ack = "bad" })
               assert(not ok)
               errors[#errors + 1] = tostring(err)
               local runs = 0
               local function body() runs = runs + 1 end
               local _, denied = pcall(mare.exec.run, { tool = "probe", call_id = "bad" }, body)
               local before = #mare.store.read(path)
               f:append({ type = "custom", data = "still allowed" })
               f:append({ type = "tool_state", state = "started", call_id = "one" }, { ack = "one" })
               mare.exec.run({ tool = "probe", call_id = "one" }, body)
               f:append_batch({ { type = "custom" },
                   { type = "tool_state", state = "started", call_id = "two" } }, { ack = "two" })
               mare.exec.run({ tool = "probe", call_id = "two" }, body)
               local after = #mare.store.read(path)
               f:close()
               return table.concat(errors, "\n"), tostring(denied), before, after, runs"#,
        )
        .await;
        assert_eq!(
            errors.matches("ack requires a tool_state started record with the same call_id").count(),
            5,
            "{errors}"
        );
        assert!(denied.contains("EXEC_NOT_DURABLE"), "{denied}");
        assert_eq!(before, 1, "rejected acknowledgements must not write any records beyond the header");
        assert_eq!(after, 5, "header, custom records and correctly acknowledged starts are retained");
        assert_eq!(runs, 2);
        h.shutdown().await;
    })
    .await
}

/// The transcript service must not write a child session in an explicitly ephemeral run.
#[tokio::test]
async fn an_ephemeral_session_refuses_a_child_transcript_without_blocking_tools() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "ephemeral-child.txt", "content": "ok" } }] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        let (ok, err): (bool, String) = eval(
            &h,
            r#"local ok, err = pcall(S.child, S, C, { run_id = "ephemeral", seq = 1, label = "probe" })
               return ok, tostring(err)"#,
        )
        .await;
        assert!(!ok && err.contains("without a saved session"), "{err}");
        let child_dir = env.home.path().join("state/sessions").join(mare_store::cwd_slug(&env.cwd)).join("agents");
        assert!(!child_dir.exists(), "ephemeral child transcript was written");
        h.prompt("write the file", json!({})).await.unwrap();
        assert_eq!(std::fs::read_to_string(env.cwd.join("ephemeral-child.txt")).unwrap(), "ok");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn every_entry_is_written_exactly_once() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        h.prompt("one", json!({})).await.unwrap();
        h.prompt("two", json!({})).await.unwrap();
        expose(&h);
        let path: String = eval(&h, "return S:info(nil).path").await;
        h.shutdown().await;
        let ids: Vec<String> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter_map(|v| v["id"].as_str().map(str::to_string))
            .collect();
        let mut uniq = ids.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(ids.len(), uniq.len(), "duplicate entries: {ids:?}");
    })
    .await
}

#[tokio::test]
async fn failed_session_write_blocks_side_effecting_tools() {
    local(async {
        let env = TestEnv::new().await;
        // a regular file where the sessions dir belongs: every session write fails (also as root)
        std::fs::create_dir_all(env.home.path().join("state")).unwrap();
        std::fs::write(env.home.path().join("state/sessions"), "").unwrap();
        let marker = env.cwd.join("tool-ran");
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": create_file_cmd(&marker) } }] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).build().await;
        let res = h.prompt("touch it", json!({})).await.unwrap();
        assert!(res["error"].as_str().unwrap_or("").contains("session write failed"), "{res}");
        assert!(!marker.exists(), "a tool with side effects ran although the session could not be persisted");
        h.shutdown().await;
    })
    .await
}

/// During a persistence fault no fallback model answers (SPEC §3.6 part four: the retry layer,
/// other credentials and other models must not run on their own while the record is stale).
#[tokio::test]
async fn a_persistence_fault_never_switches_to_a_fallback_model() {
    local(async {
        let env = TestEnv::new().await;
        let quota = json!({ "error": "quota exhausted", "kind": "quota", "retryable": false });
        let h = env
            .host()
            .faux(json!([quota, { "text": "from the fallback" }]))
            .config(json!({ "fallback_models": ["faux/echo2"] }))
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"FAIL, FALLBACKS = true, 0
               C:on("agent/persist", function() if FAIL then return { error = "disk full" } end end, { priority = 1000 })
               C:on("llm/fallback", function() FALLBACKS = FALLBACKS + 1 end)"#,
        )
        .await;
        let res = h.prompt("first", json!({})).await.unwrap();
        assert!(res["error"].is_string() && res["text"] == "", "the failed request stands: {res}");
        assert_eq!(eval::<i64>(&h, "return FALLBACKS").await, 0, "no fallback during the fault");
        // the fallback's scripted answer was never consumed: the next (healthy) request gets it
        exec(&h, "FAIL = false").await;
        let res = h.prompt("second", json!({})).await.unwrap();
        assert_eq!(res["text"], "from the fallback", "{res}");
        h.shutdown().await;
    })
    .await
}

/// A persistence fault stops every tool — read-only ones too — and is cleared only after the
/// records that failed are written again, in order (SPEC §3.6 part 4); a later successful write
/// alone doesn't clear it.
#[tokio::test]
async fn persistence_fault_stops_all_tools_until_missing_records_are_rewritten() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "ls", "arguments": { "path": "." } }] },
            { "tool_calls": [{ "name": "ls", "arguments": { "path": "." } }] },
            { "text": "recovered" }
        ]);
        let h = env.host().faux(script).build().await;
        expose(&h);
        exec(
            &h,
            r#"FAIL = true
            local function fail() if FAIL then return { error = "disk full" } end end
            C:on("agent/persist", fail, { priority = 1000 })
            C:on("agent/tool-state", fail, { priority = 1000 })
            RESULTS = {}
            C:on("agent/tool-result", function(e) RESULTS[#RESULTS + 1] = e end)"#,
        )
        .await;
        let res = h.prompt("first", json!({})).await.unwrap();
        assert!(res["error"].as_str().unwrap_or("").contains("can't be saved"), "{res}");
        let (count, result_status, execution_status): (i64, String, String) =
            eval(&h, "return #RESULTS, RESULTS[1].result_status, RESULTS[1].execution_status").await;
        assert_eq!((count, result_status.as_str(), execution_status.as_str()), (1, "persist-failed", "unknown"));
        exec(&h, "FAIL = false").await;
        let res = h.prompt("second", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        let path: String = eval(&h, "return S:info(nil).path").await;
        h.shutdown().await;
        let msgs: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|e| e["type"] == "message")
            .map(|e| e["message"].clone())
            .collect();
        let text = |m: &Value| {
            m["content"]
                .as_array()
                .map(|a| a.iter().filter_map(|b| b["text"].as_str()).collect::<String>())
                .unwrap_or_default()
        };
        let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
        // the failed records came back first, in their original order, then the new ones
        assert_eq!(&roles[..4], ["user", "assistant", "tool_result", "user"], "{roles:?}");
        assert_eq!(text(&msgs[0]), "first");
        assert!(text(&msgs[2]).starts_with("Not run: the session can't be saved"), "read-only ls was stopped too");
        assert_eq!(text(&msgs[3]), "second");
        let second_ls = msgs.iter().filter(|m| m["role"] == "tool_result").nth(1).expect("second ls result");
        assert!(!text(second_ls).starts_with("Not run"), "tools run again after recovery: {}", text(second_ls));
    })
    .await
}

#[tokio::test]
async fn sub_session_is_a_normal_session_readable_while_written() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        global(&h, "U", h.service_table("ui").unwrap());
        let (path, listed, roles, parent, mh): (String, usize, String, String, i64) = eval(
            &h,
            r#"
            local c = S:child(C, { run_id = "run1", seq = 2, label = "review api" })
            c.append({ type = "message", message = { role = "user", content = { { type = "text", text = "check it" } } } })
            c.append({ type = "message", message = { role = "assistant", content = { { type = "text", text = "ok" } } } })
            local entries = mare.store.read(c.path)       -- still open for writing
            S:open_transcript(C, c.path)
            local roles = {}
            for _, e in ipairs(entries) do if e.type == "message" then roles[#roles + 1] = e.message.role end end
            local got
            U:widget(C, "probe", { render = function(w, max_h) got = max_h; return ui.Line({}) end })
            return c.path, #S:children(C, "run1"), table.concat(roles, ","), entries[1].parent_session, got
        "#,
        )
        .await;
        assert!(path.replace('\\', "/").contains("/agents/run1/002-review-api.jsonl"), "{path}");
        assert_eq!((listed, roles.as_str()), (1, "user,assistant"));
        let sid: String = eval(&h, "return S:info(nil).id").await;
        assert_eq!(parent, sid);
        assert!(mh >= 1, "widget render(width, max_height) got {mh}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn prepared_session_journal_does_not_activate_before_commit() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().config(json!({ "plugins": { "session": { "enabled": false } } })).build().await;
        let (before, after): (String, bool) = eval(
            &h,
            r#"
            local f = mare.store.open(mare.paths.state .. "/prepared.jsonl", {defer_activation=true})
            f:append({type="session", version=2, id="prepared"})
            local entry = {type="tool_state", state="started", call_id="p"}
            local _, err = pcall(f.append, f, entry, {ack="p"})
            f:activate()
            local ok = pcall(f.append, f, entry, {ack="p"})
            f:close()
            return tostring(err), ok
        "#,
        )
        .await;
        assert!(before.contains("active session journal"), "{before}");
        assert!(after);
        h.shutdown().await;
    })
    .await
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

async fn probe_cancelled_tool_writer_requests(nested: bool) {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "SEED" }])).build().await;
        expose(&h);
        h.prompt("seed", json!({})).await.unwrap();
        global(&h, "NESTED", nested);
        let (queued_record, queued_child, running_closed, delivered_closed, attaching_closed): (i64, i64, bool, bool, bool) = eval(&h, r#"
            local open = mare.store.open
            local entered_tx, entered_rx = mare.task.channel()
            local release_tx, release_rx = mare.task.channel()
            mare.store.open = function(path, opts)
              if opts and opts.auxiliary and path:find('001%-running') then
                entered_tx:send(true); release_rx:recv()
              end
              return open(path, opts)
            end
            local function launch(id, fn)
              assert(C:bail('agent/tool-state', {call_id=id, name='probe', state='started', durable=true}) == true)
              return mare.task.spawn(function()
                return mare.exec.run({tool='probe', call_id=id}, function()
                  if not NESTED then return fn() end
                  local co = coroutine.create(function() return coroutine.wrap(fn)() end)
                  local ok, result = coroutine.resume(co)
                  assert(ok, result)
                  return result
                end)
              end)
            end
            local running = launch('run', function() return S:child(C, {run_id='cancel', seq=1, label='running'}) end)
            assert(mare.task.timeout(2000, function() entered_rx:recv() end), 'worker did not enter open')
            local record = launch('record', function() return S:record(nil, 'cancel-queued', {}, {persist=true}) end)
            local child = launch('child', function() return S:child(C, {run_id='cancel', seq=2, label='queued'}) end)
            mare.task.sleep(30)
            record:abort(); child:abort(); running:abort()
            pcall(record.wait, record); pcall(child.wait, child); pcall(running.wait, running)
            release_tx:send(true)
            mare.task.sleep(50)
            mare.store.open = open
            local list = S:children(nil, 'cancel')
            local running_closed, queued_child = true, 0
            for _, c in ipairs(list) do
              if c.path:find('001%-running') then
                local running, closed = false, false
                for _, e in ipairs(mare.store.read(c.path)) do
                  if e.type == 'state' and e.state == 'running' then running = true end
                  if e.type == 'state' and e.state == 'closed' then closed = true end
                end
                running_closed = not running or closed
                local ok, file = pcall(mare.store.open, c.path, {auxiliary=true})
                if ok then file:close() end
                running_closed = running_closed and ok
              elseif c.path:find('002%-queued') then
                queued_child = queued_child + 1
              end
            end
            local channel = mare.task.channel
            local ready_tx, ready_rx = channel()
            mare.task.channel = function(...)
              local tx, rx = channel(...)
              if mare.exec.current() then
                mare.task.channel = channel
                local original = rx
                rx = { recv = function() local result = original:recv(); ready_tx:send(true); mare.task.sleep(10000); return result end }
              end
              return tx, rx
            end
            local delivered = launch('delivered', function() return S:child(C, {run_id='cancel', seq=3, label='delivered'}) end)
            assert(mare.task.timeout(2000, function() ready_rx:recv() end), 'worker did not deliver')
            delivered:abort(); pcall(delivered.wait, delivered)
            mare.task.sleep(50)
            local delivered_closed = false
            for _, c in ipairs(S:children(nil, 'cancel')) do
              if c.path:find('003%-delivered') then
                for _, e in ipairs(mare.store.read(c.path)) do
                  if e.type == 'state' and e.state == 'closed' then delivered_closed = true end
                end
              end
            end
            local attaching_tx, attaching_rx = channel()
            local attaching = launch('attaching', function()
              local caller = {on_dispose=function() attaching_tx:send(true); mare.task.sleep(10000) end}
              return S:child(caller, {run_id='cancel', seq=4, label='attaching'})
            end)
            assert(mare.task.timeout(2000, function() attaching_rx:recv() end), 'caller registration did not start')
            attaching:abort(); pcall(attaching.wait, attaching)
            mare.task.sleep(50)
            local attaching_closed = false
            for _, c in ipairs(S:children(nil, 'cancel')) do
              if c.path:find('004%-attaching') then
                for _, e in ipairs(mare.store.read(c.path)) do
                  if e.type == 'state' and e.state == 'closed' then attaching_closed = true end
                end
              end
            end
            return #S:records(nil, 'cancel-queued'), queued_child, running_closed, delivered_closed, attaching_closed
        "#).await;
        assert_eq!((queued_record, queued_child, running_closed, delivered_closed, attaching_closed), (0, 0, true, true, true));
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn cancelled_tool_writer_requests_do_not_outlive_their_callers() {
    probe_cancelled_tool_writer_requests(false).await;
}

#[tokio::test]
async fn nested_coroutines_cancel_tool_writer_requests_and_handoff() {
    probe_cancelled_tool_writer_requests(true).await;
}

#[tokio::test]
async fn cancelled_host_record_during_attachment_write_stops_before_record_commit() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        global(&h, "STORE_SOURCE", include_str!("../../../../mare-plugin/preset/plugins/lua/session/store.lua"));
        global(&h, "TEST_PATH", env.cwd.join("cancel-image.jsonl").to_string_lossy().to_string());
        let (records, no_file, attachment_exists): (i64, bool, bool) = eval(&h, r#"
            local image = { type='message', message={ role='user', content={{type='image', mime='image/png', data='SU1BR0U='}} } }
            local state = {id='image-test', generation='image-gen', planned=TEST_PATH, list={image}, entries={}}
            local store = assert(load(STORE_SOURCE, '@session/store.lua'))()({ctx=C, S=state, dir='.'})
            local write = mare.fs.write
            local ready_tx, ready_rx = mare.task.channel()
            local release_tx, release_rx = mare.task.channel()
            local image_path
            mare.fs.write = function(path, ...)
              local result = write(path, ...)
              if path:find('cancel%-image%.attachments/') then
                image_path = path; ready_tx:send(true); release_rx:recv()
              end
              return result
            end
            assert(C:bail('agent/tool-state', {call_id='image', name='probe', state='started', durable=true}) == true)
            local task = mare.task.spawn(function()
              mare.exec.run({tool='probe', call_id='image'}, function()
                return store.run_host(function(valid)
                  return store.add({type='custom', kind='cancel-image'}, true, nil, valid)
                end, {id=state.id, generation=state.generation})
              end)
            end)
            assert(mare.task.timeout(2000, function() ready_rx:recv() end), 'attachment did not start')
            task:abort(); pcall(task.wait, task)
            release_tx:send(true)
            mare.task.sleep(50)
            mare.fs.write = write
            local count = 0
            for _, entry in ipairs(state.list) do if entry.kind == 'cancel-image' then count = count + 1 end end
            return count, state.file == nil and state.path == nil, mare.fs.exists(image_path)
        "#).await;
        assert_eq!(records, 0);
        assert!(no_file, "the interrupted parent writer must be released");
        assert!(attachment_exists, "the already issued attachment write is not rolled back");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn cancelling_a_tool_spawn_closes_its_scope_under_the_tool_policy() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "DENIED_PATH", env.cwd.join("cancelled-close-escape").to_string_lossy().to_string());
        let (closed, confined): (bool, bool) = eval(
            &h,
            r#"
            mare.proc.sandbox.set_current('read-only')
            local closed, confined = false, false
            mare.exec.run({tool='probe'}, function()
              local ready_tx, ready_rx = mare.task.channel()
              local task = mare.task.spawn(function()
                local guard <close> = setmetatable({}, {__close=function()
                  closed = mare.exec.current() ~= nil
                  confined = not pcall(mare.fs.write, DENIED_PATH, 'unsafe')
                end})
                ready_tx:send(true)
                mare.task.sleep(10000)
              end)
              ready_rx:recv()
              task:abort(); pcall(task.wait, task)
            end)
            return closed, confined
        "#,
        )
        .await;
        assert!(closed && confined);
        assert!(!env.cwd.join("cancelled-close-escape").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cancelled_or_replaced_host_request_never_starts_the_next_attachment() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        global(&h, "STORE_SOURCE", include_str!("../../../../mare-plugin/preset/plugins/lua/session/store.lua"));
        global(&h, "TEST_DIR", env.cwd.to_string_lossy().to_string());
        let (cancel_count, owner_count, first_written, released): (i64, i64, bool, bool) = eval(&h, r#"
            local function probe(mode)
              local image = {type='message', message={role='user', content={
                {type='image', mime='image/png', data='RklSU1Q='},
                {type='image', mime='image/png', data='U0VDT05E'},
              }}}
              local state = {id='image-test', generation='image-gen', planned=TEST_DIR .. '/' .. mode .. '.jsonl', list={image}, entries={}}
              local store = assert(load(STORE_SOURCE, '@session/store.lua'))()({ctx=C, S=state, dir='.'})
              local ready_tx, ready_rx = mare.task.channel()
              local release_tx, release_rx = mare.task.channel()
              local done_tx, done_rx = mare.task.channel()
              local write, paths = mare.fs.write, {}
              mare.fs.write = function(path, ...)
                local result = write(path, ...)
                if path:find(mode .. '%.attachments/') then
                  paths[#paths+1] = path
                  if #paths == 1 then ready_tx:send(true); release_rx:recv() end
                end
                return result
              end
              local call_id = 'image-' .. mode
              assert(C:bail('agent/tool-state', {call_id=call_id, name='probe', state='started', durable=true}) == true)
              local task = mare.task.spawn(function()
                pcall(mare.exec.run, {tool='probe', call_id=call_id}, function()
                  return store.run_host(function(valid)
                    return store.add({type='custom', kind='cancel-image'}, true, nil, valid)
                  end, {id=state.id, generation=state.generation})
                end)
                done_tx:send(true)
              end)
              assert(mare.task.timeout(2000, function() ready_rx:recv() end), 'first attachment did not start')
              if mode == 'cancel' then task:abort(); pcall(task.wait, task) else state.generation = 'replacement'; state.path = nil end
              release_tx:send(true)
              if mode == 'owner' then assert(mare.task.timeout(2000, function() done_rx:recv() end)) else mare.task.sleep(50) end
              mare.fs.write = write
              return #paths, mare.fs.exists(paths[1]), state.file == nil and state.path == nil
            end
            local a, aw, ar = probe('cancel')
            local b, bw, br = probe('owner')
            return a, b, aw and bw, ar and br
        "#).await;
        assert_eq!((cancel_count, owner_count), (1, 1), "no later attachment should be issued");
        assert!(first_written, "already issued writes remain on disk");
        assert!(released, "the interrupted writer must be released");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn finished_tool_coroutines_remain_dead_after_success_and_error() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (success, failed, success_resume, failed_resume): (String, String, bool, bool) = eval(
            &h,
            r#"
            local success, failed
            mare.exec.run({tool='probe'}, function() success = coroutine.running() end)
            pcall(mare.exec.run, {tool='probe'}, function() failed = coroutine.running(); error('expected') end)
            local success_status, failed_status = coroutine.status(success), coroutine.status(failed)
            return success_status, failed_status, coroutine.resume(success), coroutine.resume(failed)
        "#,
        )
        .await;
        assert_eq!((success.as_str(), failed.as_str(), success_resume, failed_resume), ("dead", "dead", false, false));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn nested_coroutine_yields_and_cancelled_closers_keep_tool_policy() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "DENIED_PATH", env.cwd.join("nested-close-escape").to_string_lossy().to_string());
        let (manual, closed, confined): (bool, bool, bool) = eval(&h, r#"
            mare.proc.sandbox.set_current('read-only')
            local manual = mare.exec.run({tool='probe'}, function()
              local co = coroutine.create(function()
                local value = coroutine.yield('pause')
                mare.task.sleep(1)
                return value
              end)
              local a, first = coroutine.resume(co)
              local status = coroutine.status(co)
              local b, last = coroutine.resume(co, 'resumed')
              return a and first == 'pause' and status == 'suspended' and b and last == 'resumed' and coroutine.status(co) == 'dead'
            end)
            local closed, confined = false, false
            local ready_tx, ready_rx = mare.task.channel()
            local task = mare.task.spawn(function()
              mare.exec.run({tool='probe'}, function()
                local co = coroutine.create(function()
                  coroutine.wrap(function()
                    local guard <close> = setmetatable({}, {__close=function()
                      closed = mare.exec.current() ~= nil
                      confined = not pcall(mare.fs.write, DENIED_PATH, 'unsafe')
                    end})
                    ready_tx:send(true)
                    mare.task.sleep(10000)
                  end)()
                end)
                assert(coroutine.resume(co))
              end)
            end)
            assert(mare.task.timeout(2000, function() ready_rx:recv() end))
            task:abort(); pcall(task.wait, task)
            return manual, closed, confined
        "#).await;
        assert!(manual && closed && confined);
        assert!(!env.cwd.join("nested-close-escape").exists());
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn failed_tool_and_wrapped_coroutines_close_scopes_under_their_policy() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "DENIED_PATH", env.cwd.join("error-close-escape").to_string_lossy().to_string());
        let (direct, nested, closer, manual, dead, errors): (bool, bool, bool, bool, bool, bool) = eval(
            &h,
            r#"
            mare.proc.sandbox.set_current('read-only')
            local direct, nested, closer, manual, confined = false, false, false, false, true
            local thread
            local function scope(mark, fail)
              return setmetatable({}, {__close=function()
                mark()
                confined = confined and mare.exec.current() ~= nil and not pcall(mare.fs.write, DENIED_PATH, 'unsafe')
                if fail then error('closer-error') end
              end})
            end
            local ok1, err1 = pcall(mare.exec.run, {tool='probe'}, function()
              thread = coroutine.running()
              local guard <close> = scope(function() direct = true end)
              mare.task.sleep(1)
              error('direct-error')
            end)
            local dead = coroutine.status(thread) == 'dead'
            local direct_closer, failed_thread = false, nil
            local ok4, err4 = pcall(mare.exec.run, {tool='probe'}, function()
              failed_thread = coroutine.running()
              local guard <close> = scope(function() direct_closer = true end, true)
              error('direct-before-close-error')
            end)
            dead = dead and coroutine.status(failed_thread) == 'dead'
            local ok2, err2 = pcall(mare.exec.run, {tool='probe'}, function()
              coroutine.wrap(function()
                local guard <close> = scope(function() nested = true end)
                mare.task.sleep(1)
                error('nested-error')
              end)()
            end)
            local ok3, err3 = pcall(mare.exec.run, {tool='probe'}, function()
              coroutine.wrap(function()
                local guard <close> = scope(function() closer = true end, true)
                error('before-close-error')
              end)()
            end)
            mare.exec.run({tool='probe'}, function()
              local co = coroutine.create(function()
                local guard <close> = scope(function() manual = true end)
                error('manual-error')
              end)
              local ok = coroutine.resume(co)
              assert(not ok and not manual, 'resume must leave error scope for explicit close')
              coroutine.close(co)
            end)
            return direct and direct_closer and confined, nested and confined, closer and confined, manual, dead,
              not ok4 and tostring(err4):find('direct%-before%-close%-error') ~= nil and
              not ok1 and tostring(err1):find('direct%-error') ~= nil and
              not ok2 and tostring(err2):find('nested%-error') ~= nil and
              not ok3 and tostring(err3):find('closer%-error') ~= nil
        "#,
        )
        .await;
        assert_eq!((direct, nested, closer, manual, dead, errors), (true, true, true, true, true, true));
        assert!(!env.cwd.join("error-close-escape").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn image_reference_repairs_partial_objects_and_refuses_real_attachment_write_failure() {
    local(async {
        let env=TestEnv::new().await;
        let h=env.host().faux(json!([{"text":"one"},{"text":"two"},{"text":"three"}])).build().await;
        expose(&h);
        let image=json!({"type":"image","mime":"image/png","data":"AQIDBA=="});
        let first=h.prompt("first",json!({"images":[image.clone()]})).await.unwrap();
        assert!(first["error"].is_null(),"{first}");
        let path: String=eval(&h,"return S:info(nil).path").await;
        let directory=std::path::PathBuf::from(path.trim_end_matches(".jsonl").to_owned()+".attachments");
        let name: String=eval(&h,"return mare.crypto.sha256(string.char(1,2,3,4))..'.png'").await;
        let object=directory.join(name);
        std::fs::write(&object,b"partial previous crash").unwrap();
        let repaired=h.prompt("repair",json!({"images":[image.clone()]})).await.unwrap();
        assert!(repaired["error"].is_null(),"{repaired}");
        assert_eq!(std::fs::read(&object).unwrap(),[1,2,3,4],"an existing path cannot stand in for a complete object");
        let backup=directory.with_extension("backup");
        std::fs::rename(&directory,&backup).unwrap();
        std::fs::write(&directory,b"not a directory").unwrap();
        let failed=h.prompt("refused image",json!({"images":[image]})).await.unwrap();
        assert!(failed["error"].is_string(),"real attachment write failure must refuse the turn: {failed}");
        let persisted:i64=eval(&h,"local n=0;for _,e in ipairs(S:entries(nil)) do if e.type=='message' and e.message.role=='user' then n=n+1 end end;return n").await;
        assert_eq!(persisted,2,"a failed attachment reference must not enter the durable journal");
        h.shutdown().await;
        std::fs::remove_file(&directory).unwrap();
        std::fs::rename(&backup,&directory).unwrap();
    }).await
}

#[tokio::test]
async fn full_attachment_digest_keeps_colliding_short_prefixes_as_distinct_objects() {
    local(async {
        let env=TestEnv::new().await;
        let h=env.host().faux(json!([{"text":"first"},{"text":"second"}])).build().await;
        expose(&h);
        exec(&h,r#"
            local digest=mare.crypto.sha256
            mare.crypto.sha256=function(bytes)
                if bytes=='FIRST-OBJECT' then return string.rep('0',16)..string.rep('a',48) end
                if bytes=='SECOND-OBJECT' then return string.rep('0',16)..string.rep('b',48) end
                return digest(bytes)
            end
        "#).await;
        for bytes in ["FIRST-OBJECT","SECOND-OBJECT"] {
            global(&h,"OBJECT_BYTES",bytes.to_owned());
            let image:String=eval(&h,"return mare.crypto.base64_encode(OBJECT_BYTES)").await;
            let result=h.prompt(bytes,json!({"images":[{"type":"image","mime":"image/png","data":image}]})).await.unwrap();
            assert!(result["error"].is_null(),"{result}");
        }
        let path:String=eval(&h,"return S:info(nil).path").await;
        let objects=std::path::PathBuf::from(path.trim_end_matches(".jsonl").to_owned()+".attachments");
        let first=format!("{}{}.png","0".repeat(16),"a".repeat(48));
        let second=format!("{}{}.png","0".repeat(16),"b".repeat(48));
        assert_eq!(std::fs::read(objects.join(&first)).unwrap(),b"FIRST-OBJECT");
        assert_eq!(std::fs::read(objects.join(&second)).unwrap(),b"SECOND-OBJECT");
        let raw=std::fs::read_to_string(&path).unwrap();
        let names:Vec<String>=raw.lines().map(|line|serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|entry|entry["type"]=="message" && entry["message"]["role"]=="user")
            .flat_map(|entry|entry["message"]["content"].as_array().unwrap().clone())
            .filter_map(|block|block["attachment"].as_str().map(str::to_owned)).collect();
        assert_eq!(names,vec![first,second],"the journal must retain distinct complete SHA256 identities");
        h.shutdown().await;
        let h=env.host().resume().build().await;
        expose(&h);
        let count:i64=eval(&h,"local n=0;for _,m in ipairs(A:messages(nil)) do for _,b in ipairs(m.content or {}) do if b.type=='image' then assert(b.data and #b.data>0);n=n+1 end end end;return n").await;
        assert_eq!(count,2,"both older image references survive the deliberate short-prefix collision and restart");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn failed_image_staging_cannot_remove_a_concurrent_committed_message() {
    local(async {
        let env=TestEnv::new().await;
        let h=env.host().faux(json!([{"text":"seeded"}])).build().await;
        expose(&h);
        h.prompt("seed",json!({})).await.unwrap();
        let state:String=eval(&h,r#"
            local entered_tx,entered_rx=mare.task.channel()
            local release_tx,release_rx=mare.task.channel()
            local done_tx,done_rx=mare.task.channel()
            local original=mare.fs.write
            mare.fs.write=function(path,bytes,opts)
                if path:find('%.attachments/') and bytes=='FAIL-A' then
                    entered_tx:send(true)
                    release_rx:recv()
                    return nil,'controlled image staging failure'
                end
                return original(path,bytes,opts)
            end
            local a={role='user',content={{type='text',text='failed A'},{type='image',mime='image/png',data=mare.crypto.base64_encode('FAIL-A')}}}
            local b={role='user',content={{type='text',text='committed B'}}}
            local preparing=mare.task.spawn(function() done_tx:send(C:bail('agent/persist',{message=a,durable=true})) end)
            entered_rx:recv()
            local accepted=C:bail('agent/persist',{message=b,durable=true})
            assert(accepted==true,'concurrent B must really commit')
            local b_id=S:entry_id(nil,b)
            release_tx:send(true)
            local rejected=done_rx:recv()
            preparing:wait()
            mare.fs.write=original
            local a_count,b_count=0,0
            for _,entry in ipairs(S:entries(nil)) do
                if entry.type=='message' then
                    if entry.message==a then a_count=a_count+1 end
                    if entry.message==b then b_count=b_count+1 end
                end
            end
            return mare.json.encode({a_count=a_count,b_count=b_count,a_id=S:entry_id(nil,a) or false,
                b_id=b_id,leaf=S:leaf(nil),error=rejected and rejected.error})
        "#).await;
        let state:serde_json::Value=serde_json::from_str(&state).unwrap();
        assert_eq!(state["a_count"],0,"failed image A must leave no session-list entry: {state}");
        assert_eq!(state["b_count"],1,"A must never delete B's committed list tail: {state}");
        assert_eq!(state["a_id"],false,"failed A must not retain an entry identity: {state}");
        assert_eq!(state["leaf"],state["b_id"],"leaf and committed message index must agree: {state}");
        assert!(state["error"].is_string(),"{state}");
        h.shutdown().await;
        let h=env.host().resume().build().await;
        expose(&h);
        let history:String=eval(&h,"return mare.json.encode(A:messages(nil))").await;
        assert!(history.contains("committed B") && !history.contains("failed A"),"journal and in-memory commit must agree after restart: {history}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn generic_operation_receipt_is_atomic_detached_and_restored_before_a_compaction_tail() {
    local(async {
        let env=TestEnv::new().await;
        let h=env.host().build().await;
        expose(&h);
        let (replayed,queued,path):(bool,i64,String)=eval(&h,r#"
            A:follow_up(nil,'cancelled image',{images={{type='image',mime='image/png',data='AQIDBA=='}}})
            local identity={request_id='operation-1',kind='test/clear',fingerprint=mare.crypto.sha256('{}')}
            local claim=assert(S:claim_operation(nil,identity,mare.task.token()))
            assert(claim.status=='claimed')
            local input=A:queued(nil).follow
            local result={ok=true,cancelled=mare.json.array(input)}
            local operation={request_id=identity.request_id,kind=identity.kind,fingerprint=identity.fingerprint,claim_id=claim.claim_id,result=result}
            assert(S:commit(nil,{version=1,messages={},inbox={steer={},follow={}},operation=operation},{}))
            local first=assert(S:claim_operation(nil,identity,mare.task.token()))
            assert(first.status=='replayed' and first.receipt.result.cancelled[1].images[1].data=='AQIDBA==')
            first.receipt.result.cancelled[1].text='mutated receipt snapshot'
            local second=assert(S:claim_operation(nil,identity,mare.task.token()))
            assert(second.receipt.result.cancelled[1].text=='cancelled image')
            A:follow_up(nil,'newer pending input')
            local conflict,err=S:claim_operation(nil,{request_id=identity.request_id,kind='different',fingerprint=identity.fingerprint},mare.task.token())
            assert(not conflict and err:find('conflict',1,true))
            assert(S:append_compaction(nil,'receipt recovery summary',nil,1,{}, {method='local'}))
            return second.status=='replayed',#A:queued(nil).follow,S:info(nil).path
        "#).await;
        assert!(replayed);
        assert_eq!(queued,1,"replaying a result cannot clear a newer input");
        h.shutdown().await;
        let h=env.host().build().await;
        expose(&h);
        global(&h,"SESSION_PATH",path);
        let partial:bool=eval(&h,r#"
            local ro=mare.store.open(SESSION_PATH,{existing=true,defer_activation=true})
            local tail=mare.store.read_tail_snapshot(ro)
            ro:close()
            return tail.partial
        "#).await;
        assert!(partial,"the receipt must precede the actual partial-restore boundary");
        h.shutdown().await;
        let h=env.host().resume().build().await;
        expose(&h);
        let (text,data,queued):(String,String,i64)=eval(&h,r#"
            local replay=assert(S:claim_operation(nil,{request_id='operation-1',kind='test/clear',fingerprint=mare.crypto.sha256('{}')},mare.task.token()))
            assert(replay.status=='replayed')
            local input=replay.receipt.result.cancelled[1]
            return input.text,input.images[1].data,#A:queued(nil).follow
        "#).await;
        assert_eq!((text,data,queued),("cancelled image".into(),"AQIDBA==".into(),1));
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn generic_operation_claim_coordinates_duplicates_and_caller_cancellation() {
    local(async {
        let env=TestEnv::new().await;
        let h=env.host().build().await;
        expose(&h);
        let (waited,retried):(bool,bool)=eval(&h,r#"
            local identity={request_id='duplicate-1',kind='test/operation',fingerprint=mare.crypto.sha256('input')}
            local leader_cancel=mare.task.token()
            local leader=assert(S:claim_operation(nil,identity,leader_cancel))
            local started_tx,started_rx=mare.task.channel()
            local result_tx,result_rx=mare.task.channel()
            local duplicate=mare.task.spawn(function()
                started_tx:send(true)
                result_tx:send(table.pack(S:claim_operation(nil,identity,mare.task.token())))
            end)
            started_rx:recv()
            local result={value='one committed result'}
            assert(S:commit(nil,{version=1,messages={},inbox={steer={},follow={}},operation={
                request_id=identity.request_id,kind=identity.kind,fingerprint=identity.fingerprint,claim_id=leader.claim_id,result=result,
            }},{}))
            local answer=result_rx:recv();duplicate:wait()
            assert(answer[1] and answer[1].status=='replayed')
            local failed={request_id='cancelled-claim',kind='test/operation',fingerprint=identity.fingerprint}
            local cancelled=mare.task.token()
            local pending=assert(S:claim_operation(nil,failed,cancelled))
            cancelled:cancel()
            local accepted=S:commit(nil,{version=1,messages={},inbox={steer={},follow={}},operation={
                request_id=failed.request_id,kind=failed.kind,fingerprint=failed.fingerprint,claim_id=pending.claim_id,result={should_not_commit=true},
            }},{})
            assert(not accepted)
            S:release_operation(nil,pending,'cancelled')
            local retry=assert(S:claim_operation(nil,failed,mare.task.token()))
            S:release_operation(nil,retry,'test complete')
            return answer[1].receipt.result.value=='one committed result',retry.status=='claimed'
        "#).await;
        assert!(waited && retried);
        h.shutdown().await;
    }).await
}
