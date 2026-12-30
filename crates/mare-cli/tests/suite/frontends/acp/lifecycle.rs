//! Unknown sessions and process termination as seen by an ACP client.

use super::*;

/// ACP: a session-scoped request naming a session that does not exist or is not active is
/// `-32002` Resource not found, with the session id in `data`.
#[test]
fn acp_requests_for_an_unknown_session_are_resource_not_found() {
    let (mut rpc, home) = acp(json!([{ "text": "ok" }]));
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let sid = "no-such-session";
    for (method, params) in [
        ("session/resume", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] })),
        ("session/load", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] })),
        ("session/fork", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] })),
        ("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "x" }] })),
        ("session/set_config_option", json!({ "sessionId": sid, "configId": "model", "value": "faux/echo" })),
        ("session/close", json!({ "sessionId": sid })),
    ] {
        let res = rpc.call_raw(method, params, |_| json!(null));
        assert_eq!(res["error"]["code"], -32002, "{method}: {res}");
        assert_eq!(res["error"]["data"]["sessionId"], sid, "{method}: {res}");
        assert!(
            res["error"]["data"]["message"].as_str().is_some_and(|m| m.contains(sid)),
            "{method}: the explanation stays in data: {res}"
        );
    }
    rpc.kill_and_wait();
}

/// `MARE_HOME/config/init.lua` that writes `marker` from an `app/shutdown` handler.
#[cfg(unix)]
fn shutdown_marker(home: &std::path::Path) -> std::path::PathBuf {
    let marker = home.join("shutdown-ran");
    let config = home.join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("init.lua"),
        format!(
            r#"mare.on("app/shutdown", function()
  local f = assert(io.open({marker:?}, "w"))
  f:write("ok")
  f:close()
end)
"#
        ),
    )
    .unwrap();
    marker
}

/// Send SIGTERM and wait for the exit; returns the status and how long it took.
#[cfg(unix)]
fn sigterm_and_wait(rpc: &mut RpcClient) -> (std::process::ExitStatus, std::time::Duration) {
    use std::time::{Duration, Instant};
    let child = rpc.child.as_mut().expect("child");
    let t0 = Instant::now();
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let deadline = t0 + Duration::from_secs(15);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            return (status, t0.elapsed());
        }
        assert!(Instant::now() < deadline, "mare acp did not exit after SIGTERM");
        // sleep-ok: polling child.try_wait() after SIGTERM with a 15s deadline
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// An idle `mare acp` exits on SIGTERM right away, through the normal shutdown (plugins see
/// app/shutdown), instead of waiting out the forced-exit deadline.
#[cfg(unix)]
#[test]
fn acp_sigterm_while_idle_exits_promptly_through_normal_shutdown() {
    let home = tempfile::tempdir().unwrap();
    let marker = shutdown_marker(home.path());
    let mut rpc = acp_in_home(home.path(), json!([{ "text": "ok" }]), &[], &[]);
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    assert!(s["result"]["sessionId"].is_string(), "{s}");

    let (status, took) = sigterm_and_wait(&mut rpc);
    // the forced exit fires at 5 s and skips app/shutdown; well under it means the normal path
    assert!(took < std::time::Duration::from_millis(2500), "idle SIGTERM took {took:?}");
    assert!(marker.exists(), "app/shutdown must run before exit");
    assert_eq!(status.code(), Some(143), "{status:?}");
}

/// With a turn in flight, SIGTERM cancels it and still shuts down through app/shutdown.
#[cfg(unix)]
#[test]
fn acp_sigterm_during_a_turn_cancels_it_and_shuts_down_normally() {
    let home = tempfile::tempdir().unwrap();
    let marker = shutdown_marker(home.path());
    let mut rpc = acp_in_home(home.path(), json!([{ "text": "x".repeat(4000), "delay_ms": 20 }]), &[], &[]);
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();
    let _ = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "long" }] }));
    loop {
        let m = rpc.read();
        if m["params"]["update"]["content"]["text"].as_str().is_some_and(|t| t.starts_with('x')) {
            break;
        }
    }

    let (status, took) = sigterm_and_wait(&mut rpc);
    assert!(took < std::time::Duration::from_millis(4000), "SIGTERM during a turn took {took:?}");
    assert!(marker.exists(), "app/shutdown must run before exit");
    assert_eq!(status.code(), Some(143), "{status:?}");
}

/// ACP `session/list` and `session/resume` must include user `fork` sessions (which carry
/// `parent_session_id` in their header) and exclude sessions archived via `{type="archive"}`.
#[test]
fn acp_lists_and_resumes_fork_sessions_and_hides_archived_sessions() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(ws.path()).unwrap();
    let cwd_str = cwd.to_string_lossy().to_string();

    let sessions_dir = home.path().join("state/sessions/proj-test");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let write_sess = |file: &str, lines: &[serde_json::Value]| {
        let mut content = String::new();
        for l in lines {
            content.push_str(&l.to_string());
            content.push('\n');
        }
        std::fs::write(sessions_dir.join(file), content).unwrap();
    };
    let main_id = "aaaaaaaa-1111-2222-3333-444444444444";
    let fork_id = "bbbbbbbb-1111-2222-3333-444444444444";
    let arch_id = "cccccccc-1111-2222-3333-444444444444";
    let unarch_id = "dddddddd-1111-2222-3333-444444444444";
    let agent_id = "eeeeeeee-1111-2222-3333-444444444444";
    write_sess(
        "main.jsonl",
        &[
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"session_id":main_id,"cwd":cwd_str,"name":"Main Session","created_at_ms":1700000001000i64}),
            json!({"type":"message","entry_id":"m1","created_at_ms":1700000001001i64,"message":{"role":"user","content":[{"type":"text","text":"hi"}]}}),
        ],
    );
    write_sess(
        "fork.jsonl",
        &[
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"session_id":fork_id,"parent_session_id":main_id,"cwd":cwd_str,"name":"Forked Session","created_at_ms":1700000002000i64}),
            json!({"type":"message","entry_id":"m1","created_at_ms":1700000002001i64,"message":{"role":"user","content":[{"type":"text","text":"hi fork"}]}}),
        ],
    );
    write_sess(
        "archived.jsonl",
        &[
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"session_id":arch_id,"cwd":cwd_str,"name":"Archived Session","created_at_ms":1700000003000i64}),
            json!({"type":"message","entry_id":"m1","created_at_ms":1700000003001i64,"message":{"role":"user","content":[{"type":"text","text":"bye"}]}}),
            json!({"type":"archive","archived":true,"created_at_ms":1700000003002i64}),
        ],
    );
    write_sess(
        "unarchived.jsonl",
        &[
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"session_id":unarch_id,"cwd":cwd_str,"name":"Unarchived Session","created_at_ms":1700000004000i64}),
            json!({"type":"message","entry_id":"m1","created_at_ms":1700000004001i64,"message":{"role":"user","content":[{"type":"text","text":"back"}]}}),
            json!({"type":"archive","archived":true,"created_at_ms":1700000004002i64}),
            json!({"type":"archive","archived":false,"created_at_ms":1700000004003i64}),
        ],
    );
    let agent_dir = sessions_dir.join("agents/run-1");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("subagent.jsonl"),
        format!(
            "{}\n{}\n",
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"session_id":agent_id,"parent_session_id":main_id,"cwd":cwd_str,"name":"Subagent Session","created_at_ms":1700000005000i64}),
            json!({"type":"message","entry_id":"m1","created_at_ms":1700000005001i64,"message":{"role":"user","content":[{"type":"text","text":"child"}]}}),
        ),
    )
    .unwrap();

    let mut rpc = acp_in_home(home.path(), json!([{ "text": "ok" }]), &[], &[]);
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));

    let listed = rpc.call_raw("session/list", json!({ "cwd": cwd_str }), |_| json!(null));
    let ids: Vec<String> = listed["result"]["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("expected sessions array: {listed}"))
        .iter()
        .filter_map(|s| s["sessionId"].as_str().map(str::to_string))
        .collect();
    assert!(ids.contains(&main_id.to_string()), "main session must be listed: {ids:?}");
    assert!(ids.contains(&fork_id.to_string()), "user fork session must be listed by ACP: {ids:?}");
    assert!(ids.contains(&unarch_id.to_string()), "unarchived session must be listed by ACP: {ids:?}");
    assert!(!ids.contains(&arch_id.to_string()), "archived session must NOT be listed by ACP: {ids:?}");
    assert!(!ids.contains(&agent_id.to_string()), "subagent session must NOT be listed by ACP: {ids:?}");

    let res_fork =
        rpc.call_raw("session/resume", json!({ "sessionId": fork_id, "cwd": cwd_str, "mcpServers": [] }), |_| {
            json!(null)
        });
    assert!(res_fork.get("error").is_none(), "ACP must be able to resume user fork session: {res_fork}");

    let res_arch =
        rpc.call_raw("session/resume", json!({ "sessionId": arch_id, "cwd": cwd_str, "mcpServers": [] }), |_| {
            json!(null)
        });
    assert_eq!(res_arch["error"]["code"], -32002, "archived session must not be resumable via ACP: {res_arch}");

    let res_agent =
        rpc.call_raw("session/resume", json!({ "sessionId": agent_id, "cwd": cwd_str, "mcpServers": [] }), |_| {
            json!(null)
        });
    assert_eq!(res_agent["error"]["code"], -32002, "subagent session must not be resumable via ACP: {res_agent}");

    rpc.kill_and_wait();
}

/// An in-place session rekey triggered by a plugin during a turn must keep the client-facing ACP
/// `sessionId` fixed, must not abort the in-flight prompt or leak its
/// `in_flight_prompts` slot, and must keep streaming updates and accepting follow-up prompts and
/// `session/close` under the original ACP `sessionId`.
#[test]
fn acp_in_place_session_rekey_preserves_client_session_id_and_inflight_prompt() {
    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("rekeyed-session-id");
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("rekey-test.lua"),
        format!(
            r#"return {{
  name = "rekey-test",
  inject = {{ "session" }},
  apply = function(ctx)
    local rekeyed = false
    ctx:on("agent/settled", function(ev)
      if rekeyed or (ev and ev.busy) then return end
      rekeyed = true
      ctx.session:switch({{ kind = "new" }})
      local info = ctx.session:info()
      local f = assert(io.open({marker:?}, "w"))
      f:write(tostring(info and info.session_id or ""))
      f:close()
    end)
  end,
}}
"#
        ),
    )
    .unwrap();

    let mut rpc = acp_in_home(
        home.path(),
        json!([
            { "text": "turn-1-before-rekey" },
            { "text": "turn-2-after-rekey" }
        ]),
        &[],
        &[],
    );
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("session/new failed: {s}")).to_string();

    // Turn 1 triggers an in-place rekey via `agent/settled` before `host.prompt()` returns.
    let id1 =
        rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "first" }] }));
    let mut turn1_updates = Vec::new();
    let p1 = loop {
        let m = rpc.read();
        if m["method"] == "session/update" {
            turn1_updates.push(m);
        } else if m["id"] == id1 {
            break m;
        }
    };
    assert_eq!(p1["result"]["stopReason"], "end_turn", "in-place rekey must not cancel in-flight prompt: {p1}");
    assert!(
        turn1_updates.iter().all(|u| u["params"]["sessionId"] == sid),
        "every turn 1 update must use original ACP sessionId {sid}: {turn1_updates:?}"
    );
    let turn1_text: String =
        turn1_updates.iter().filter_map(|u| u["params"]["update"]["content"]["text"].as_str()).collect();
    assert!(turn1_text.contains("turn-1-before-rekey"), "missing turn 1 text under {sid}: {turn1_text:?}");
    let new_internal_sid = std::fs::read_to_string(&marker).expect("rekey plugin must have run").trim().to_string();
    assert!(
        !new_internal_sid.is_empty() && new_internal_sid != sid,
        "expected in-place rekey to a new id: orig={sid}, new={new_internal_sid}"
    );

    // Turn 2 using the original ACP sessionId must succeed (no -32002 and no leaked in_flight_prompts).
    let id2 =
        rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "second" }] }));
    let mut turn2_updates = Vec::new();
    let p2 = loop {
        let m = rpc.read();
        if m["method"] == "session/update" {
            turn2_updates.push(m);
        } else if m["id"] == id2 {
            break m;
        }
    };
    assert_eq!(p2["result"]["stopReason"], "end_turn", "follow-up prompt under original ACP sessionId failed: {p2}");
    assert!(
        turn2_updates.iter().all(|u| u["params"]["sessionId"] == sid),
        "every turn 2 update must use original ACP sessionId {sid}: {turn2_updates:?}"
    );
    let turn2_text: String =
        turn2_updates.iter().filter_map(|u| u["params"]["update"]["content"]["text"].as_str()).collect();
    assert!(turn2_text.contains("turn-2-after-rekey"), "missing turn 2 text under {sid}: {turn2_text:?}");

    // Closing via the original ACP sessionId must succeed.
    let closed = rpc.call_raw("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(closed.get("error").is_none(), "session/close with original ACP sessionId failed: {closed}");

    rpc.kill_and_wait();
}

/// ACP `session/list` must populate `updatedAt` from logical last activity time (RFC 3339) and
/// order by logical activity rather than file mtime (touching/rewriting an older session's file
/// without new messages must not bump its `updatedAt` or sort position).
#[test]
fn acp_session_list_returns_rfc3339_updated_at_and_ignores_file_mtime_drift() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(ws.path()).unwrap();
    let cwd_str = cwd.to_string_lossy().to_string();

    let sessions_dir = home.path().join("state/sessions/proj-updated-at");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let older_id = "11111111-1111-2222-3333-444444444444";
    let newer_id = "22222222-1111-2222-3333-444444444444";
    let empty_id = "33333333-1111-2222-3333-444444444444";

    let newer_path = sessions_dir.join("newer.jsonl");
    let older_path = sessions_dir.join("older.jsonl");
    let empty_path = sessions_dir.join("empty.jsonl");

    std::fs::write(
        &newer_path,
        format!(
            "{}\n{}\n",
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"session_id":newer_id,"cwd":cwd_str,"name":"Newer","created_at_ms":1700000010000i64}),
            json!({"type":"message","entry_id":"m1","created_at_ms":1700000020500i64,"message":{"role":"user","content":[{"type":"text","text":"latest activity"}]}}),
        ),
    )
    .unwrap();
    std::fs::write(
        &empty_path,
        format!(
            "{}\n",
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"session_id":empty_id,"cwd":cwd_str,"name":"No Messages","created_at_ms":1700000015000i64}),
        ),
    )
    .unwrap();
    // Set deterministic mtimes (60s newer for `older.jsonl`) without sleeping so `older.jsonl`
    // has a strictly newer filesystem mtime while its logical activity remains earlier.
    std::fs::write(
        &older_path,
        format!(
            "{}\n{}\n{}\n",
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"session_id":older_id,"cwd":cwd_str,"name":"Older","created_at_ms":1700000001000i64}),
            json!({"type":"message","entry_id":"m1","created_at_ms":1700000005000i64,"message":{"role":"user","content":[{"type":"text","text":"older activity"}]}}),
            json!({"type":"name","name":"Older Renamed","created_at_ms":1700000099000i64}),
        ),
    )
    .unwrap();
    let base_mtime = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    for (path, offset_secs) in [(&newer_path, 0u64), (&empty_path, 10), (&older_path, 60)] {
        let times = std::fs::FileTimes::new().set_modified(base_mtime + std::time::Duration::from_secs(offset_secs));
        std::fs::OpenOptions::new().write(true).open(path).unwrap().set_times(times).unwrap();
    }
    assert!(
        std::fs::metadata(&older_path).unwrap().modified().unwrap()
            > std::fs::metadata(&newer_path).unwrap().modified().unwrap()
    );

    let mut rpc = acp_in_home(home.path(), json!([{ "text": "ok" }]), &[], &[]);
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));

    let listed = rpc.call_raw("session/list", json!({ "cwd": cwd_str }), |_| json!(null));
    let sessions =
        listed["result"]["sessions"].as_array().unwrap_or_else(|| panic!("expected sessions array: {listed}"));
    assert_eq!(sessions.len(), 3, "expected 3 sessions: {sessions:?}");
    let got: Vec<(&str, Option<&str>)> =
        sessions.iter().map(|s| (s["sessionId"].as_str().unwrap_or(""), s["updatedAt"].as_str())).collect();
    assert_eq!(
        got,
        vec![
            (newer_id, Some("2023-11-14T22:13:40.5Z")),
            (empty_id, Some("2023-11-14T22:13:35Z")),
            (older_id, Some("2023-11-14T22:13:25Z")),
        ],
        "session/list must return logical RFC 3339 updatedAt and order descending by activity: {sessions:?}"
    );

    rpc.kill_and_wait();
}

/// ACP `session/new` and `session/load` must advertise executable slash commands via
/// `available_commands_update` (respecting `local_only` and `availability`), and advertised
/// commands must actually execute when sent via `session/prompt`.
#[test]
fn acp_advertises_and_executes_available_slash_commands_on_new_and_load() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(ws.path()).unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("acp-cmds-test.lua"),
        r#"return {
  name = "acp-cmds-test",
  inject = { "commands", "task" },
  apply = function(ctx)
    ctx.commands:register("workspace-probe", {
      description = "Read workspace directories",
      run = function() return table.concat(mare.workspace.dirs(), "\n") end,
    })
    ctx.commands:register("ping", {
      description = "Echo arguments back",
      args = "<msg>",
      run = function(args)
        return "pong:" .. tostring(args or "")
      end,
    })
    ctx.commands:register("local-secret", {
      description = "Local TUI only",
      local_only = true,
      run = function()
        return "must not run over ACP"
      end,
    })
    ctx.commands:register("tui-only", {
      description = "Requires connected TUI",
      availability = "tui",
      run = function()
        return "must not run headless"
      end,
    })
    ctx.commands:register("running-only", {
      description = "Only during an active turn",
      availability = "running",
      run = function()
        return "must not advertise idle"
      end,
    })
    ctx.task:spawn(function()
      while not mare.fs.exists("register-command") do mare.task.sleep(10) end
      local dispose = ctx.commands:register("late-command", {
        description = "Registered while idle",
        run = function() return "late" end,
      })
      while not mare.fs.exists("remove-command") do mare.task.sleep(10) end
      dispose()
    end)
  end,
}
"#,
    )
    .unwrap();

    let mut rpc = acp_in_home(
        home.path(),
        json!([
            { "text": "llm reply 1" },
            { "text": "llm reply 2" }
        ]),
        &[],
        &[],
    );
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));

    // 1. `session/new` publishes `available_commands_update` immediately after `NewSessionResponse`.
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("session/new failed: {s}")).to_string();

    let new_cmds_msg = rpc.read();
    assert_eq!(new_cmds_msg["method"], "session/update", "expected session/update: {new_cmds_msg}");
    assert_eq!(new_cmds_msg["params"]["sessionId"], sid);
    assert_eq!(new_cmds_msg["params"]["update"]["sessionUpdate"], "available_commands_update");
    let new_cmds = new_cmds_msg["params"]["update"]["availableCommands"]
        .as_array()
        .unwrap_or_else(|| panic!("missing availableCommands: {new_cmds_msg}"));
    let new_names: Vec<&str> = new_cmds.iter().filter_map(|c| c["name"].as_str()).collect();
    assert!(new_names.contains(&"ping"), "custom executable command must be advertised: {new_names:?}");
    assert!(new_names.contains(&"compact"), "built-in /compact must be advertised: {new_names:?}");
    assert!(!new_names.contains(&"local-secret"), "local_only command must be excluded: {new_names:?}");
    assert!(!new_names.contains(&"tui-only"), "tui-only command must be excluded: {new_names:?}");
    assert!(!new_names.contains(&"running-only"), "running-only command must be excluded: {new_names:?}");
    assert!(!new_names.contains(&"lua"), "local_only /lua must be excluded: {new_names:?}");
    for tui_cmd in [
        "debug",
        "doctor",
        "hotkeys",
        "terminal-setup",
        "show-reasoning",
        "commands",
        "skills",
        "statusline",
        "notifications",
        "copy",
        "theme",
        "login",
        "context",
        "profile",
        "plugins",
        "news",
        "agents",
        "session",
        "exit",
        "init",
    ] {
        assert!(!new_names.contains(&tui_cmd), "TUI-only /{tui_cmd} must be excluded from ACP: {new_names:?}");
    }
    for text_cmd in ["help", "status", "config", "model", "effort", "memory"] {
        assert!(new_names.contains(&text_cmd), "text-returning /{text_cmd} must be advertised in ACP: {new_names:?}");
    }
    for (name, hint) in
        [("config", "[filter]"), ("model", "[provider/id]"), ("effort", "[level]"), ("memory", "[add [--user] <text>]")]
    {
        let definition = new_cmds.iter().find(|c| c["name"] == name).unwrap_or_else(|| panic!("missing /{name}"));
        assert_eq!(definition["input"]["hint"], hint);
    }
    for (name, hint) in [("name", "<title>"), ("add-dir", "<path>"), ("web", "[mode|search|fetch <value>]")] {
        let command = new_cmds.iter().find(|c| c["name"] == name).unwrap();
        assert_eq!(command["input"]["hint"], hint);
    }
    let add_dir = new_cmds.iter().find(|c| c["name"] == "add-dir").unwrap();
    assert_eq!(add_dir["description"], "Add a directory to the workspace (/add-dir <path>)");
    let ping_def = new_cmds.iter().find(|c| c["name"] == "ping").unwrap();
    assert_eq!(ping_def["input"]["hint"], "<msg>");

    // Registry changes while idle must publish without any session/prompt.
    std::fs::write(cwd.join("register-command"), "").unwrap();
    let late = rpc.read();
    assert_eq!(late["params"]["update"]["sessionUpdate"], "available_commands_update", "{late}");
    assert!(
        late["params"]["update"]["availableCommands"].as_array().unwrap().iter().any(|c| c["name"] == "late-command"),
        "{late}"
    );
    std::fs::write(cwd.join("remove-command"), "").unwrap();
    let removed = rpc.read();
    assert_eq!(removed["params"]["update"]["sessionUpdate"], "available_commands_update", "{removed}");
    assert!(
        !removed["params"]["update"]["availableCommands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "late-command"),
        "{removed}"
    );
    std::fs::remove_file(cwd.join("register-command")).unwrap();
    std::fs::remove_file(cwd.join("remove-command")).unwrap();

    // 2. Executing an advertised command via `session/prompt` runs `commands.run`, not the LLM.
    let id1 = rpc.request(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "/ping hello world" }] }),
    );
    let mut cmd_updates = Vec::new();
    let p1 = loop {
        let m = rpc.read();
        if m["method"] == "session/update" {
            cmd_updates.push(m);
        } else if m["id"] == id1 {
            break m;
        }
    };
    assert_eq!(p1["result"]["stopReason"], "end_turn", "slash command prompt failed: {p1}");
    let cmd_text: String =
        cmd_updates.iter().filter_map(|u| u["params"]["update"]["content"]["text"].as_str()).collect();
    assert_eq!(cmd_text, "pong:hello world", "command output must stream as agent_message_chunk: {cmd_updates:?}");

    for (line, expected) in [
        ("/help", "/help"),
        ("/config", "option"),
        ("/status", "version"),
        ("/memory", "AGENTS.md"),
        ("/model", "Current model:"),
        ("/effort", "Effort:"),
        ("/web mode disabled", "web_search mode: disabled"),
        ("/web", "mode: disabled"),
    ] {
        let id = rpc.request(
            "session/prompt",
            json!({
                "sessionId": sid, "prompt": [{ "type": "text", "text": line }]
            }),
        );
        let (result, updates) = read_until(&mut rpc, id, Some(&sid));
        assert_eq!(result["result"]["stopReason"], "end_turn", "{result}");
        assert!(
            updates.iter().any(|u| u["content"]["text"].as_str().is_some_and(|text| text.contains(expected))),
            "{updates:?}"
        );
    }
    let extra = cwd.join("extra");
    std::fs::create_dir_all(&extra).unwrap();
    let id = rpc.request(
        "session/prompt",
        json!({
            "sessionId": sid, "prompt": [{ "type": "text", "text": format!("/add-dir {}", extra.display()) }]
        }),
    );
    let (result, _) = read_until(&mut rpc, id, Some(&sid));
    assert_eq!(result["result"]["stopReason"], "end_turn", "{result}");
    let id = rpc.request(
        "session/prompt",
        json!({
            "sessionId": sid, "prompt": [{ "type": "text", "text": "/workspace-probe" }]
        }),
    );
    let (result, updates) = read_until(&mut rpc, id, Some(&sid));
    assert_eq!(result["result"]["stopReason"], "end_turn", "{result}");
    assert!(
        updates.iter().any(|u| u["content"]["text"]
            .as_str()
            .is_some_and(|text| text.contains(&extra.to_string_lossy().to_string()))),
        "{updates:?}"
    );

    // 3. Normal prompts and filesystem paths still reach the LLM (and persist history for load).
    let id2 =
        rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "hello llm" }] }));
    let mut llm_updates = Vec::new();
    let p2 = loop {
        let m = rpc.read();
        if m["method"] == "session/update" {
            llm_updates.push(m);
        } else if m["id"] == id2 {
            break m;
        }
    };
    assert_eq!(p2["result"]["stopReason"], "end_turn", "{p2}");
    let llm_text: String =
        llm_updates.iter().filter_map(|u| u["params"]["update"]["content"]["text"].as_str()).collect();
    assert!(llm_text.contains("llm reply 1"), "normal prompt must still hit LLM: {llm_text:?}");

    // 4. Built-in advertised command (`/name`) executes cleanly too.
    let id3 = rpc.request(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "/name Named Via ACP" }] }),
    );
    let p3 = loop {
        let m = rpc.read();
        if m["id"] == id3 {
            break m;
        }
    };
    assert_eq!(p3["result"]["stopReason"], "end_turn", "/name command failed: {p3}");

    let memory_id = rpc.request(
        "session/prompt",
        json!({
            "sessionId": sid,
            "prompt": [{ "type": "text", "text": "/memory add --user ACP memory sentinel" }]
        }),
    );
    let (memory_result, _) = read_until(&mut rpc, memory_id, Some(&sid));
    assert_eq!(memory_result["result"]["stopReason"], "end_turn", "{memory_result}");
    let memory_path = home.path().join("config/AGENTS.md");
    let deadline =
        std::time::Instant::now() + mare_cli::testkit::scaled_test_timeout(std::time::Duration::from_secs(10));
    while !std::fs::read_to_string(&memory_path).is_ok_and(|s| s.contains("ACP memory sentinel")) {
        assert!(std::time::Instant::now() < deadline, "ACP /memory did not write the instruction");
        // sleep-ok: poll the existing asynchronous command's real file write.
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // Close and reload via `session/load` to verify discovery + execution on loaded sessions.
    let closed = rpc.call_raw("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(closed.get("error").is_none(), "session/close failed: {closed}");

    let listing = rpc.call_raw("session/list", json!({ "cwd": cwd }), |_| json!(null));
    assert!(
        listing["result"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|session| { session["sessionId"] == sid && session["title"] == "Named Via ACP" }),
        "{listing}"
    );

    let load_id = rpc.request("session/load", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] }));
    let loaded = loop {
        let m = rpc.read();
        if m["id"] == load_id {
            break m;
        }
    };
    assert!(loaded.get("error").is_none(), "session/load failed: {loaded}");
    let load_cmd_update = rpc.read();
    assert_eq!(load_cmd_update["method"], "session/update", "expected session/update after load: {load_cmd_update}");
    assert_eq!(load_cmd_update["params"]["sessionId"], sid);
    assert_eq!(load_cmd_update["params"]["update"]["sessionUpdate"], "available_commands_update");
    let load_names: Vec<&str> = load_cmd_update["params"]["update"]["availableCommands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    assert!(load_names.contains(&"ping"), "loaded session must advertise /ping: {load_names:?}");
    assert!(!load_names.contains(&"local-secret"), "loaded session must exclude local_only: {load_names:?}");
    assert!(!load_names.contains(&"tui-only"), "loaded session must exclude tui-only: {load_names:?}");
    assert!(!load_names.contains(&"theme"), "loaded session must exclude TUI-only /theme: {load_names:?}");

    // Execute advertised command on the loaded session.
    let id4 = rpc.request(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "/ping after-load" }] }),
    );
    let mut after_updates = Vec::new();
    let p4 = loop {
        let m = rpc.read();
        if m["method"] == "session/update" {
            after_updates.push(m);
        } else if m["id"] == id4 {
            break m;
        }
    };
    assert_eq!(p4["result"]["stopReason"], "end_turn", "loaded-session slash command failed: {p4}");
    let after_text: String =
        after_updates.iter().filter_map(|u| u["params"]["update"]["content"]["text"].as_str()).collect();
    assert_eq!(after_text, "pong:after-load", "{after_updates:?}");

    rpc.kill_and_wait();
}

/// Live `commands.list({ available = true })` reflects active turn busy state, and advertised
/// mid-turn commands execute while idle-only commands remain unavailable.
#[test]
fn acp_available_commands_track_live_busy_state() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(ws.path()).unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("acp-live-sync.lua"),
        r#"return {
  name = "acp-live-sync",
   inject = { "commands", "tools" },
  apply = function(ctx)
    local release_tx, release_rx = mare.task.channel()
    ctx.commands:register("midturn-only", {
      description = "Only available while a turn runs",
      availability = "running",
      run = function()
        release_tx:send(true)
        return "midturn-executed"
      end,
    })
    ctx.tools:register("probe_and_add_provider", {
       description = "Inspect live available commands mid-turn",
      side_effect = "external",
      parameters = { type = "object", additionalProperties = false },
      execute = function()
        local live = ctx.commands:list({ available = true }).data
        local names = {}
        for _, c in ipairs(live) do
          names[c.name] = true
        end
        assert(names["midturn-only"], "midturn-only must be available while busy")
        assert(names["compact"], "/compact must remain available to queue while busy")
        assert(not names["init"], "idle-only /init must be excluded while busy")
        local ok = mare.task.timeout(10000, function()
          return release_rx:recv()
        end)
        assert(ok, "timed out waiting for /midturn-only to run mid-turn")
        return { content = "probed-ok" }
      end,
    })
  end,
}
"#,
    )
    .unwrap();

    let mut rpc = acp_in_home(
        home.path(),
        json!([
            { "tool_calls": [{ "name": "probe_and_add_provider", "arguments": {} }] },
            { "text": "all-synced" }
        ]),
        &["--permission", "auto", "--approval-policy", "never"],
        &[],
    );
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    // Drain initial available_commands_update (idle state).
    let init_cmds = rpc.read();
    assert_eq!(init_cmds["params"]["update"]["sessionUpdate"], "available_commands_update");

    let p1 =
        rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "run probe" }] }));
    let mut updates = Vec::new();
    // Wait until turn 1 advertises `/midturn-only` (and drops `/init`).
    loop {
        let m = rpc.read();
        if m["method"] == "session/update" {
            let u = m["params"]["update"].clone();
            let has_midturn = u["sessionUpdate"] == "available_commands_update"
                && u["availableCommands"].as_array().is_some_and(|arr| {
                    let names: Vec<&str> = arr.iter().filter_map(|c| c["name"].as_str()).collect();
                    names.contains(&"midturn-only") && names.contains(&"compact") && !names.contains(&"init")
                });
            updates.push(u);
            if has_midturn {
                break;
            }
        } else {
            panic!("unexpected response before mid-turn available_commands_update: {m}");
        }
    }

    // Idle-only `/init` must still be rejected while turn 1 is in flight.
    let p_idle =
        rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "/init" }] }));
    let r_idle = loop {
        let m = rpc.read();
        if m["method"] == "session/update" {
            updates.push(m["params"]["update"].clone());
        } else if m["id"] == p_idle {
            break m;
        }
    };
    assert_eq!(r_idle["error"]["code"], -32602, "idle-only /init must fail while busy: {r_idle}");

    // Advertised `/midturn-only` MUST succeed mid-turn (releasing turn 1's probe tool).
    let p_mid = rpc.request(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "/midturn-only" }] }),
    );
    let mut r_mid = None;
    let mut r1 = None;
    while r_mid.is_none() || r1.is_none() {
        let m = rpc.read();
        if m["method"] == "session/update" {
            updates.push(m["params"]["update"].clone());
        } else if m["id"] == p_mid {
            r_mid = Some(m);
        } else if m["id"] == p1 {
            r1 = Some(m);
        }
    }
    let r_mid = r_mid.unwrap();
    let r1 = r1.unwrap();
    assert_eq!(r_mid["result"]["stopReason"], "end_turn", "/midturn-only must succeed mid-turn: {r_mid}");
    assert_eq!(r1["result"]["stopReason"], "end_turn", "{r1}");
    assert!(
        updates.iter().any(|u| {
            u["sessionUpdate"] == "agent_message_chunk"
                && u["content"]["text"].as_str().is_some_and(|t| t.contains("midturn-executed"))
        }),
        "expected /midturn-only output in session updates: {updates:?}"
    );
    rpc.kill_and_wait();
}

/// An ACP slash skill with an attached image must go through the shared command expansion path
/// and deliver both the expanded instructions and original image to the provider.
#[test]
fn acp_skill_slash_prompt_with_image_expands_and_preserves_attachment() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(ws.path()).unwrap();
    let skills = home.path().join("skills");
    std::fs::create_dir_all(skills.join("img-skill")).unwrap();
    std::fs::write(
        skills.join("img-skill/SKILL.md"),
        "---\nname: img-skill\ndescription: inspect the attached image\n---\nACP_IMAGE_SKILL_SENTINEL: inspect the screenshot.\n",
    )
    .unwrap();
    let config_dir = home.path().join("config");
    let plugins_dir = config_dir.join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        config_dir.join("init.lua"),
        format!("mare.plugin('context', {{ skill_dirs = {{ {:?} }} }})\n", skills.to_string_lossy()),
    )
    .unwrap();
    std::fs::write(
        plugins_dir.join("acp-image-capture.lua"),
        r#"return {
  name = "acp-image-capture",
  inject = { "commands", "llm", "agent", "task" },
  apply = function(ctx)
    local captured = {}
    ctx.task:spawn(function()
      for i = 1, 2 do
        while not mare.fs.exists("start-background-" .. i) do mare.task.sleep(10) end
        ctx.agent:prompt("BACKGROUND_" .. i)
      end
    end)
    ctx:on("queue/changed", function(ev)
      if ev.items and #ev.items > 0 then
        mare.fs.write("skill-queued", "yes")
      end
    end)
    local disposer, err = ctx.llm:register_provider({
      provider = "capture",
      no_key = true,
      default_model = "m1",
      models = { { model_id = "m1", name = "Capture", input = { "text", "image" }, reasoning = false } },
      stream = function(req, sink)
        local text, images = {}, {}
        local last_user
        for _, message in ipairs(req.messages or {}) do
          if message.role == "user" then last_user = message end
        end
        for _, block in ipairs(last_user and last_user.content or {}) do
          local i = type(block.text) == "string" and block.text:match("^BACKGROUND_(%d+)$")
          if i then
            mare.fs.write("background-started-" .. i, "yes")
            while not mare.fs.exists("release-background-" .. i) do mare.task.sleep(10) end
            mare.fs.write("background-finished-" .. i, "yes")
            sink({ type = "text_delta", delta = "background finished" })
            return { role = "assistant", content = { { type = "text", text = "background finished" } }, stop_reason = "stop" }
          end
        end
        for _, message in ipairs(req.messages or {}) do
          if message.role == "user" then
            for _, block in ipairs(type(message.content) == "table" and message.content or {}) do
              if block.type == "text" then
                text[#text + 1] = tostring(block.text or "")
              elseif block.type == "image" then
                images[#images + 1] = { mime = block.mime, data = block.data }
              end
            end
          end
        end
        captured = { text = table.concat(text, "\n"), images = images }
        local payload = mare.json.encode(captured)
        sink({ type = "text_delta", delta = payload })
        return { role = "assistant", content = { { type = "text", text = payload } }, stop_reason = "stop" }
      end,
    })
    assert(disposer, tostring(err))
  end,
}
"#,
    )
    .unwrap();

    let mut cmd = mare_cmd();
    cmd.args(["--model", "capture/m1", "acp"]).env("MARE_HOME", home.path()).stderr(Stdio::piped());
    let mut rpc = RpcClient::spawn_cmd(&mut cmd);
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let session = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = session["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("session/new failed: {session}"));
    assert_eq!(rpc.read()["params"]["update"]["sessionUpdate"], "available_commands_update");

    let image_data = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, super::core_and_media::PNG_1X1);
    let prompt_id = rpc.request(
        "session/prompt",
        json!({
            "sessionId": sid,
            "prompt": [
                { "type": "text", "text": "/skill:img-skill inspect this screenshot" },
                { "type": "image", "data": image_data.clone(), "mimeType": "image/png" }
            ]
        }),
    );
    let (prompt, updates) = read_until(&mut rpc, prompt_id, Some(sid));
    assert_eq!(prompt["result"]["stopReason"], "end_turn", "skill slash prompt failed: {prompt}");
    let output = updates
        .iter()
        .filter_map(|u| u["content"]["text"].as_str())
        .find(|text| text.starts_with('{'))
        .unwrap_or_else(|| panic!("provider capture payload missing: {updates:?}"));
    let captured: Value =
        serde_json::from_str(output).unwrap_or_else(|e| panic!("invalid captured payload {output:?}: {e}"));
    assert!(
        captured["text"].as_str().is_some_and(|text| text.contains("ACP_IMAGE_SKILL_SENTINEL")),
        "ACP skill command must expand before the provider prompt: {captured}"
    );
    assert_eq!(
        captured["images"].as_array().map(Vec::len),
        Some(1),
        "image attachment must survive expansion: {captured}"
    );
    assert_eq!(captured["images"][0]["data"], image_data, "provider must receive the original image data: {captured}");

    // A background turn has no ACP prompt in flight. The skill must wait for its own queued input,
    // and cancelling a queued skill must not cancel the preceding background turn.
    let wait_for_file = |path: &std::path::Path| {
        let deadline =
            std::time::Instant::now() + mare_cli::testkit::scaled_test_timeout(std::time::Duration::from_secs(10));
        while !path.exists() {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for {path:?}");
            // sleep-ok: poll a cross-process marker emitted by the actual queue/provider.
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    for i in 1..=2 {
        let queued = cwd.join("skill-queued");
        let _ = std::fs::remove_file(&queued);
        std::fs::write(cwd.join(format!("start-background-{i}")), "").unwrap();
        wait_for_file(&cwd.join(format!("background-started-{i}")));
        let id = rpc.request(
            "session/prompt",
            json!({
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": format!("/skill:img-skill queued-{i}") }]
            }),
        );
        wait_for_file(&queued);
        if i == 2 {
            rpc.notify("session/cancel", json!({ "sessionId": sid }));
            let (result, _) = read_until(&mut rpc, id, Some(sid));
            assert_eq!(result["result"]["stopReason"], "cancelled", "{result}");
            assert!(!cwd.join("background-finished-2").exists());
        }
        std::fs::write(cwd.join(format!("release-background-{i}")), "").unwrap();
        wait_for_file(&cwd.join(format!("background-finished-{i}")));
        if i == 1 {
            let (result, updates) = read_until(&mut rpc, id, Some(sid));
            assert_eq!(result["result"]["stopReason"], "end_turn", "{result}");
            assert!(
                updates.iter().any(|u| u["content"]["text"]
                    .as_str()
                    .is_some_and(|v| v.contains("queued-1") && v.contains("ACP_IMAGE_SKILL_SENTINEL"))),
                "{updates:?}"
            );
        }
    }

    rpc.kill_and_wait();
}

/// Concurrent mid-turn slash commands must join the session's `session/cancel` lifecycle:
/// cancelling while a mid-turn command is awaiting external work cancels both the command
/// and the main turn, reporting `stopReason == "cancelled"` without emitting stale output.
#[test]
fn acp_midturn_command_joins_session_cancel_lifecycle() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(ws.path()).unwrap();
    let started_flag = cwd.join("midturn-cmd-started.flag");
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    let flag_escaped = started_flag.to_string_lossy().replace('\\', "\\\\");
    std::fs::write(
        plugins_dir.join("acp-midturn-cancel.lua"),
        format!(
            r#"return {{
  name = "acp-midturn-cancel",
  inject = {{ "commands", "tools" }},
  apply = function(ctx)
    local never_tx, never_rx = mare.task.channel()
    ctx.commands:register("slow-midturn", {{
      description = "Waits on external work mid-turn until cancelled",
      availability = "running",
      run = function()
        assert(not never_tx:is_closed(), "the blocking sender must stay alive with the command")
        mare.fs.write("{flag_escaped}", "started")
        never_rx:recv()
        return "must-not-complete-after-cancel"
      end,
    }})
    ctx.tools:register("wait_forever", {{
      description = "Holds turn open until cancelled",
      side_effect = "read",
      parameters = {{ type = "object", additionalProperties = false }},
      execute = function(_, tool_ctx)
        while not (tool_ctx and tool_ctx.cancelled and tool_ctx.cancelled()) do
          mare.task.sleep(25)
        end
        return {{ content = "cancelled" }}
      end,
    }})
  end,
}}
"#
        ),
    )
    .unwrap();

    let mut rpc = acp_in_home(
        home.path(),
        json!([
            { "tool_calls": [{ "name": "wait_forever", "arguments": {} }] },
            { "text": "unreachable" }
        ]),
        &["--permission", "auto", "--approval-policy", "never"],
        &[],
    );
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    // Drain initial available_commands_update.
    let init_cmds = rpc.read();
    assert_eq!(init_cmds["params"]["update"]["sessionUpdate"], "available_commands_update");

    // Start main turn and wait until `/slow-midturn` is advertised.
    let p_main =
        rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "hold turn" }] }));
    loop {
        let m = rpc.read();
        if m["method"] == "session/update" {
            let u = &m["params"]["update"];
            let advertised = u["sessionUpdate"] == "available_commands_update"
                && u["availableCommands"].as_array().is_some_and(|arr| arr.iter().any(|c| c["name"] == "slow-midturn"));
            if advertised {
                break;
            }
        } else {
            panic!("unexpected response before /slow-midturn advertised: {m}");
        }
    }

    // Launch `/slow-midturn` mid-turn and wait on its deterministic started signal before cancelling.
    let p_cmd = rpc.request(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "/slow-midturn" }] }),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !started_flag.exists() {
        assert!(std::time::Instant::now() < deadline, "timed out waiting for /slow-midturn to start");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // Cancel the session: both the mid-turn command and main turn must settle as `cancelled`.
    rpc.notify("session/cancel", json!({ "sessionId": sid }));
    let mut r_cmd = None;
    let mut r_main = None;
    let mut post_cancel_updates = Vec::new();
    while r_cmd.is_none() || r_main.is_none() {
        let m = rpc.read();
        if m["method"] == "session/update" {
            post_cancel_updates.push(m["params"]["update"].clone());
        } else if m["id"] == p_cmd {
            r_cmd = Some(m);
        } else if m["id"] == p_main {
            r_main = Some(m);
        }
    }
    let r_cmd = r_cmd.unwrap();
    let r_main = r_main.unwrap();
    assert_eq!(r_cmd["result"]["stopReason"], "cancelled", "mid-turn command must report cancelled: {r_cmd}");
    assert_eq!(r_main["result"]["stopReason"], "cancelled", "main turn must report cancelled: {r_main}");
    assert!(
        !post_cancel_updates.iter().any(|u| {
            u["sessionUpdate"] == "agent_message_chunk"
                && u["content"]["text"].as_str().is_some_and(|t| t.contains("must-not-complete-after-cancel"))
        }),
        "cancelled mid-turn command must not emit stale completion text: {post_cancel_updates:?}"
    );

    rpc.kill_and_wait();
}
