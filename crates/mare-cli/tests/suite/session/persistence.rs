//! Persistence: listeners, ephemeral agents, one write per entry and faults while writing.

use super::*;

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
        let (code, text, raw, runs, again): (String, String, String, i64, String) = eval(
            &h,
            r#"local res = T:execute(nil, { id = "rogue-1", name = "write",
                   arguments = { path = "rogue.txt", content = "x" } },
                 { on_state = function() return true end }) -- claims durable, writes nothing
               local runs = 0
               local function body() runs = runs + 1 end
               local _, raw = pcall(mare.exec.run, { tool = "probe", call_id = "raw-1" }, body)
               local f = mare.store.open(mare.paths.state .. "/probe-journal.jsonl")
               f:append({ type = "tool_state", call_id = "raw-1", state = "started" }, { ack = "raw-1" })
               mare.exec.run({ tool = "probe", call_id = "raw-1" }, body)
               local _, again = pcall(mare.exec.run, { tool = "probe", call_id = "raw-1" }, body)
               -- many calls of one response, every start acked before any runs: none is lost
               for i = 1, 300 do
                 f:append({ type = "tool_state", call_id = "p" .. i, state = "started" }, { ack = "p" .. i })
               end
               for i = 1, 300 do mare.exec.run({ tool = "probe", call_id = "p" .. i }, body) end
               f:close()
               return tostring(res.error_code), tostring(res.content), tostring(raw), runs, tostring(again)"#,
        )
        .await;
        assert!(!env.cwd.join("rogue.txt").exists(), "a call without a durable start ran");
        assert_eq!(code, "persist_failed");
        assert!(text.contains("call rogue-1 has no durable start record"), "{text}");
        assert!(raw.contains("EXEC_NOT_DURABLE"), "{raw}");
        assert_eq!(runs, 301, "each acked start admits its call once, however many wait");
        assert!(again.contains("EXEC_NOT_DURABLE"), "an ack is single-use: {again}");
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
            C:on("agent/tool-state", fail, { priority = 1000 })"#,
        )
        .await;
        let res = h.prompt("first", json!({})).await.unwrap();
        assert!(res["error"].as_str().unwrap_or("").contains("can't be saved"), "{res}");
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
