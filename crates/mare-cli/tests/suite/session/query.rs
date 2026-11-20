//! Integration coverage for C7 session & event query (`mare.store.*` + `--rpc` `session.*`).

use std::io::BufReader;
use std::process::Stdio;

use super::*;

fn session_dir_for(cwd: &std::path::Path) -> std::path::PathBuf {
    let canonical = dunce::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    mare_shared::paths::sessions_dir().join(mare_store::cwd_slug(&canonical))
}

fn write_persisted_session(dir: &std::path::Path, file_stem: &str, lines: &[Value]) -> std::path::PathBuf {
    let path = dir.join(format!("{file_stem}.jsonl"));
    write_lines(&path, lines);
    path
}

#[tokio::test]
async fn lua_store_query_honors_exec_ctx_deny_read_live_snapshot_and_omits_spill() {
    local(async {
        let env = TestEnv::new().await;
        let sdir = session_dir_for(env.work.path());
        let denied_path = write_persisted_session(
            &sdir,
            "2026-01-01T00-00-00Z_secret-denied",
            &[
                json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"secret-denied","cwd":env.work.path(),"created":1000}),
                json!({"type":"name","name":"Secret Denied Title"}),
                json!({"type":"message","id":"sd1","timestamp":1010,"message":{"role":"user","content":"needle secret-token-denied"}}),
            ],
        );
        write_persisted_session(
            &sdir,
            "2026-01-02T00-00-00Z_allowed-parent",
            &[
                json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"allowed-parent","cwd":env.work.path(),"created":2000}),
                json!({"type":"name","name":"Allowed Parent Session"}),
                json!({"type":"message","id":"ap1","timestamp":2010,"message":{"role":"user","content":"parent needle token"}}),
            ],
        );
        write_persisted_session(
            &sdir,
            "2026-01-03T00-00-00Z_allowed-child",
            &[
                json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"allowed-child","cwd":env.work.path(),"created":3000,"parent_session":"secret-denied"}),
                json!({"type":"name","name":"Child Compaction Session"}),
                json!({"type":"message","id":"c1","timestamp":3010,"message":{"role":"user","content":"shadowed needle phrase"}}),
                json!({"type":"compaction","id":"cmp1","parent":"c1","timestamp":3020,"summary":"compacted summary","first_kept":"cmp1"}),
                json!({"type":"message","id":"c2","parent":"cmp1","timestamp":3030,"message":{"role":"user","content":"current needle phrase"}}),
            ],
        );

        let script = json!([
            {
                "text": "in-flight-step-needle",
                "tool_calls": [{ "id": "call_q1", "name": "probe_history", "arguments": {} }]
            },
            {
                "text": "probe complete"
            }
        ]);
        let h = env.host().faux(script).build().await;
        expose(&h);

        // No duplicate spill binding on mare.store.
        let has_spill: bool = eval(&h, "return mare.store.spill ~= nil").await;
        assert!(!has_spill, "mare.store.spill must not be exposed (Batch 3 P2)");

        // Outside a tool execution context, all five query primitives reject deterministically.
        let outside_err: String = eval(
            &h,
            r#"
            local ok, err = pcall(mare.store.search_sessions, { query = "needle" })
            assert(not ok, "search_sessions must fail outside tool context")
            return tostring(err)
            "#,
        )
        .await;
        assert!(outside_err.contains("history requires a tool execution context"), "{outside_err}");

        exec(
            &h,
            &format!(
                r#"
            mare.proc.sandbox.set_current({{
                level = "read-only",
                network = true,
                deny_read = {{ {} }},
                accept_partial = {{ "fs_deny_read" }},
            }})
            QUERY_REPORT = nil
            T:register("probe_history", {{
                side_effect = "read",
                description = "probe mare.store query APIs inside frozen exec context",
                parameters = {{ type = "object" }},
                execute = function()
                    local live = S:live_snapshot()
                    assert(type(live) == "table" and live.step_boundary ~= nil, "live_snapshot should expose step_boundary during turn")
                    local sessions = mare.store.search_sessions({{
                        query = "needle",
                        sort_key = "updated_at",
                        sort_direction = "desc",
                    }}, {{ live_sessions = {{ live }} }})
                    local current_only = mare.store.search_events({{
                        session_id = "allowed-child",
                        query = "needle",
                        event_filters = {{ surfaces = {{ "current" }} }},
                    }})
                    local traced_session = mare.store.trace_session({{ session_id = "allowed-child" }})
                    local traced_event = mare.store.trace_event({{
                        session_id = "allowed-child",
                        seq = 2,
                    }})
                    local read_res = mare.store.read_event({{
                        event_id = current_only.hits[1].event_id,
                        before = 1,
                        after = 1,
                    }})
                    local live_visible = mare.store.search_sessions({{
                        query = "in-flight-step-needle",
                        step_bound = false,
                    }}, {{ live_sessions = {{ live }} }})
                    local live_hidden = mare.store.search_sessions({{
                        query = "in-flight-step-needle",
                        step_bound = true,
                    }}, {{ live_sessions = {{ live }} }})
                    QUERY_REPORT = {{
                        sessions = sessions,
                        current_only = current_only,
                        traced_session = traced_session,
                        traced_event = traced_event,
                        read_res = read_res,
                        live_visible = #live_visible.hits,
                        live_hidden = #live_hidden.hits,
                    }}
                    return {{ content = "ok" }}
                end,
            }})
            "#,
                serde_json::to_string(&denied_path.to_string_lossy()).unwrap()
            ),
        )
        .await;

        let res = h.prompt("check-live-probe please", json!({})).await.unwrap();
        assert_eq!(res["text"], "probe complete", "{res}");

        let report_str: String = eval(&h, "return mare.json.encode(QUERY_REPORT)").await;
        let report: Value = serde_json::from_str(&report_str).unwrap();
        let report_json = report.to_string();
        assert!(!report_json.contains("secret-denied"), "deny_read leaked secret session id: {report_json}");
        assert!(!report_json.contains("Secret Denied Title"), "deny_read leaked title: {report_json}");
        assert!(!report_json.contains("secret-token-denied"), "deny_read leaked body: {report_json}");

        let current_hits = report["current_only"]["hits"].as_array().unwrap();
        assert_eq!(current_hits.len(), 1, "surface=current filter failed: {report}");
        assert_eq!(current_hits[0]["surface"], "current");
        assert_eq!(current_hits[0]["position"]["seq"], 4);

        assert_eq!(report["traced_session"]["parent_boundary"], true, "{report}");
        assert_eq!(report["traced_session"]["complete"], false, "{report}");
        assert_eq!(report["traced_event"]["surface"], "shadowed", "{report}");
        assert_eq!(report["traced_event"]["replaced_by"], 3, "{report}");
        assert_eq!(report["read_res"]["neighbors"].as_array().unwrap().len(), 1, "{report}");
        assert_eq!(report["live_visible"], 1, "step_bound=false should include current turn prompt: {report}");
        assert_eq!(report["live_hidden"], 0, "step_bound=true should hide in-flight step prompt: {report}");

        h.shutdown().await;
    })
    .await;
}

#[test]
fn rpc_session_query_methods_cover_search_cursor_chunk_read_trace_live_and_deny_read() {
    let home = tempfile::tempdir().unwrap();
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let canon_work = dunce::canonicalize(&work).unwrap();
    let sdir = home.path().join("state/sessions").join(mare_store::cwd_slug(&canon_work));

    // Denied session must never appear in results or lineage.
    let denied_path = write_persisted_session(
        &sdir,
        "2026-01-01T00-00-00Z_rpc-denied",
        &[
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"rpc-denied","cwd":canon_work,"created":1000}),
            json!({"type":"message","id":"rd1","timestamp":1010,"message":{"role":"user","content":"rpc needle forbidden"}}),
        ],
    );

    // Root + child session with >20 matching events, compaction lineage, and >64 KiB event.
    write_persisted_session(
        &sdir,
        "2026-01-02T00-00-00Z_rpc-root",
        &[
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"rpc-root","cwd":canon_work,"created":2000}),
            json!({"type":"name","name":"Alpha Root Topic"}),
            json!({"type":"message","id":"rr1","timestamp":2010,"message":{"role":"user","content":"root event needle"}}),
        ],
    );

    let mut child_lines = vec![
        json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"rpc-child","cwd":canon_work,"created":3000,"parent_session":"rpc-root"}),
        json!({"type":"name","name":"Beta Child Topic"}),
        json!({"type":"message","id":"rc0","timestamp":3005,"message":{"role":"user","content":"before compaction needle"}}),
        json!({"type":"compaction","id":"rcmp","parent":"rc0","timestamp":3008,"summary":"rolled up","first_kept":"rcmp"}),
    ];
    for i in 1..=25 {
        child_lines.push(json!({
            "type": "message",
            "id": format!("rm{i}"),
            "parent": if i == 1 { "rcmp".to_string() } else { format!("rm{}", i - 1) },
            "timestamp": 3010 + i,
            "message": { "role": "user", "content": format!("paginated needle entry {i}") }
        }));
    }
    let large_payload = format!("oversize marker {}", "x".repeat(70_000));
    child_lines.push(json!({
        "type": "message",
        "id": "rlarge",
        "parent": "rm25",
        "timestamp": 3100,
        "message": { "role": "user", "content": large_payload }
    }));
    let child_path = write_persisted_session(&sdir, "2026-01-03T00-00-00Z_rpc-child", &child_lines);

    write_persisted_session(
        &sdir,
        "2026-01-04T00-00-00Z_rpc-archived",
        &[
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"rpc-archived","cwd":canon_work,"created":4000}),
            json!({"type":"name","name":"Archived Needle Topic"}),
            json!({"type":"message","id":"ra1","timestamp":4010,"message":{"role":"user","content":"archived needle"}}),
            json!({"type":"archive","archived":true}),
        ],
    );

    let cfg_dir = home.path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("init.lua"),
        format!("mare.setup {{ sandbox = {{ deny_read = {{ {:?} }} }} }}\n", denied_path.to_string_lossy()),
    )
    .unwrap();

    let faux_path = home.path().join("faux.json");
    std::fs::write(&faux_path, json!([{ "text": "live-rpc-reply-marker" }]).to_string()).unwrap();

    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux_path)
        .current_dir(&work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

    let init = c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    assert!(init["result"]["protocolVersion"].is_string(), "{init}");

    // 1. Title-only search + snake_case filters.
    let titled = c.call(
        "session.search",
        json!({
            "title_query": "Beta Child",
            "filters": { "archived": false },
            "sort_key": "updated_at",
            "sort_direction": "desc"
        }),
        |_| json!(null),
    );
    let titled_hits = titled["result"]["hits"].as_array().unwrap_or_else(|| panic!("{titled}"));
    assert_eq!(titled_hits.len(), 1, "{titled}");
    assert_eq!(titled_hits[0]["session_id"], "rpc-child");
    assert!(!titled.to_string().contains("rpc-denied"), "deny_read leaked: {titled}");

    // 2. Archived filter parity.
    let archived =
        c.call("session.search", json!({ "query": "needle", "filters": { "archived": true } }), |_| json!(null));
    let arch_hits = archived["result"]["hits"].as_array().unwrap_or_else(|| panic!("{archived}"));
    assert_eq!(arch_hits.len(), 1, "{archived}");
    assert_eq!(arch_hits[0]["session_id"], "rpc-archived");

    // 3. Invalid params (-32602) when session.search_items omits session_id.
    let missing_sid = c.call("session.search_items", json!({ "query": "needle" }), |_| json!(null));
    assert_eq!(missing_sid["error"]["code"], -32602, "{missing_sid}");

    // 4. Paginated event search with stable cursor and surface filter.
    let page1 = c.call(
        "session.search_items",
        json!({
            "session_id": "rpc-child",
            "query": "paginated needle",
            "event_filters": { "surfaces": ["current"] }
        }),
        |_| json!(null),
    );
    let p1_hits = page1["result"]["hits"].as_array().unwrap_or_else(|| panic!("{page1}"));
    assert_eq!(p1_hits.len(), 20, "{page1}");
    let cursor = page1["result"]["cursor"].as_str().unwrap_or_else(|| panic!("{page1}")).to_string();

    let page2 = c.call(
        "session.search_items",
        json!({
            "session_id": "rpc-child",
            "query": "paginated needle",
            "event_filters": { "surfaces": ["current"] },
            "cursor": cursor
        }),
        |_| json!(null),
    );
    let p2_hits = page2["result"]["hits"].as_array().unwrap_or_else(|| panic!("{page2}"));
    assert_eq!(p2_hits.len(), 5, "{page2}");
    assert!(page2["result"]["cursor"].is_null(), "{page2}");
    assert!(p1_hits[0]["position"]["text_offset"].is_u64(), "{page1}");

    // The query provider adapts the store's cursor to the public next_cursor in both directions.
    let query_page1 = c.call(
        "query.call",
        json!({ "operation": "session.events", "arguments": {
            "session_id": "rpc-child", "query": "paginated needle", "event_filters": { "surfaces": ["current"] }
        } }),
        |_| json!(null),
    );
    assert_eq!(query_page1["result"]["hits"].as_array().unwrap().len(), 20, "{query_page1}");
    assert!(query_page1["result"].get("cursor").is_none(), "{query_page1}");
    let query_cursor = query_page1["result"]["next_cursor"].as_str().unwrap().to_owned();
    let query_page2 = c.call(
        "query.call",
        json!({ "operation": "session.events", "arguments": {
            "session_id": "rpc-child", "query": "paginated needle",
            "event_filters": { "surfaces": ["current"] }, "cursor": query_cursor
        } }),
        |_| json!(null),
    );
    assert_eq!(query_page2["result"]["hits"].as_array().unwrap().len(), 5, "{query_page2}");
    assert!(query_page2["result"].get("next_cursor").is_none(), "{query_page2}");

    // 5. Large event (>64 KiB) fails inline and succeeds chunked.
    let large_search =
        c.call("session.search_items", json!({ "session_id": "rpc-child", "query": "oversize marker" }), |_| {
            json!(null)
        });
    let large_eid = large_search["result"]["hits"][0]["event_id"].as_str().unwrap().to_string();
    let too_large = c.call("session.get_item", json!({ "item_id": large_eid }), |_| json!(null));
    assert!(too_large["error"]["message"].as_str().unwrap_or("").contains("QUERY_EVENT_TOO_LARGE"), "{too_large}");

    let chunk1 = c.call(
        "session.get_item",
        json!({ "item_id": large_eid, "offset": 0, "max_bytes": 4096, "before": 1 }),
        |_| json!(null),
    );
    assert!(chunk1["result"]["chunk"].is_string(), "{chunk1}");
    assert_eq!(chunk1["result"]["chunk_offset"], 0, "{chunk1}");
    assert!(chunk1["result"]["next_offset"].as_u64().is_some(), "{chunk1}");
    assert_eq!(chunk1["result"]["neighbors"].as_array().unwrap().len(), 1, "{chunk1}");

    // 6. Lineage & event trace RPCs.
    let st = c.call("session.trace", json!({ "session_id": "rpc-root" }), |_| json!(null));
    assert_eq!(st["result"]["descendants"][0]["session"]["session_id"], "rpc-child", "{st}");
    assert_eq!(st["result"]["complete"], true, "{st}");

    let et = c.call("session.trace_item", json!({ "session_id": "rpc-child", "seq": 2 }), |_| json!(null));
    assert_eq!(et["result"]["surface"], "shadowed", "{et}");
    assert_eq!(et["result"]["replaced_by"], 3, "{et}");

    // 7. Mutation invalidates old cursor (stale check).
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new().append(true).open(&child_path).unwrap();
    writeln!(
        f,
        "{}",
        json!({"type":"message","id":"appended","timestamp":3200,"message":{"role":"user","content":"extra"}})
    )
    .unwrap();
    let stale = c.call(
        "session.search_items",
        json!({
            "session_id": "rpc-child",
            "query": "paginated needle",
            "event_filters": { "surfaces": ["current"] },
            "cursor": page1["result"]["cursor"]
        }),
        |_| json!(null),
    );
    assert!(stale["error"]["message"].as_str().unwrap_or("").contains("stale history cursor"), "{stale}");

    // 8. Live session prompt opens tool journal; RPC history query must still succeed and see live session!
    let live_sid =
        c.call("state.get", json!({}), |_| json!(null))["result"]["session_id"].as_str().unwrap().to_string();
    let started =
        c.call("agent.prompt", json!({ "session_id": live_sid, "input": "live-rpc-prompt-marker" }), |_| json!(null));
    assert!(started.get("error").is_none(), "{started}");
    let prompted =
        c.call("agent.wait", json!({ "session_id": live_sid, "turn_id": started["result"]["turn_id"] }), |_| {
            json!(null)
        });
    assert!(prompted.get("error").is_none(), "{prompted}");

    let live_res = c.call(
        "session.search",
        json!({
            "query": "live-rpc-reply-marker",
            "filters": { "availability": ["live"] }
        }),
        |_| json!(null),
    );
    let live_hits = live_res["result"]["hits"].as_array().unwrap_or_else(|| panic!("{live_res}"));
    assert_eq!(live_hits.len(), 1, "live RPC session should be searchable while journal is active: {live_res}");
    assert_eq!(live_hits[0]["availability"], "live");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[test]
fn query_service_and_agent_activity_contracts_work_across_tools_and_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    let plug = home.join("config/plugins/query-activity-probe");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&plug).unwrap();

    std::fs::write(
        plug.join("init.lua"),
        r#"
return {
	name = "query-activity-probe",
	inject = { "query", "agent", "tools", "commands" },
	apply = function(ctx)
		ctx.agent:register_activity("probe", function()
			return { ok = true, nested = { count = 2 } }
		end)
		local release
		release = ctx.query:register("probe-mut", {
			source = { capability = "in-process" },
			operations = {
				["probe.mutate"] = function()
					mare.exec.check_mutation("probe mutation")
					return {}
				end,
				["probe.unregister"] = function()
					release()
					return {}
				end,
				["probe.register"] = function()
					ctx.query:register("probe-late", { source = { capability = "in-process" }, operations = { ["probe.late"] = function() return {} end } })
					return {}
				end,
				["probe.activity"] = function()
					local act = ctx.agent:activity()
					return {
						version = act.version,
						busy = act.busy,
						session_id = act.session_id,
						extra = act.extra,
					}
				end,
			},
		})
		ctx.commands:register("probe-release", {
			run = function()
				release()
			end,
		})
		ctx.commands:register("probe-register", {
			run = function()
				ctx.query:register("probe-late", { source = { capability = "in-process" }, operations = { ["probe.late"] = function() return {} end } })
			end,
		})
	end,
}
"#,
    )
    .unwrap();

    let script = dir.path().join("faux.json");
    std::fs::write(&script, serde_json::to_string(&json!([{"text":"activity-ok"}])).unwrap()).unwrap();
    std::fs::write(home.join("config/init.lua"), "mare.setup { model = \"faux/echo\" }\n").unwrap();

    let canon_work = dunce::canonicalize(&work).unwrap();
    let sdir = home.join("state/sessions").join(mare_store::cwd_slug(&canon_work));
    write_persisted_session(
        &sdir,
        "2026-01-01T00-00-00Z_q-one",
        &[
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"q-one","cwd":canon_work,"created":1000}),
            json!({"type":"name","name":"Query One"}),
            json!({"type":"message","id":"m1","timestamp":1010,"message":{"role":"user","content":"query_service_needle"}}),
        ],
    );

    let mut child = mare_cmd()
        .args(["-C", work.to_str().unwrap(), "--yolo", "--rpc"])
        .env("MARE_HOME", &home)
        .env("MARE_FAUX_SCRIPT", &script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

    c.call("initialize", json!({}), |_| json!(null));

    let providers = c.call("query.providers", json!({}), |_| json!(null));
    let names: Vec<&str> =
        providers["result"]["data"].as_array().unwrap().iter().filter_map(|p| p["name"].as_str()).collect();
    assert!(names.contains(&"persisted-sessions"), "{providers}");
    assert!(names.contains(&"live-sessions"), "{providers}");

    let search = c.call(
        "query.call",
        json!({ "operation": "session.search", "arguments": { "query": "query_service_needle" } }),
        |_| json!(null),
    );
    assert_eq!(search["result"]["provider"], "live-sessions", "{search}");
    assert_eq!(search["result"]["coverage"]["persisted"], true, "{search}");
    assert_eq!(search["result"]["hits"][0]["session_id"], "q-one", "{search}");

    let step_bound_persisted = c.call(
        "query.call",
        json!({
            "operation": "session.search",
            "arguments": { "query": "query_service_needle", "step_bound": true },
            "provider": "persisted-sessions"
        }),
        |_| json!(null),
    );
    assert!(
        step_bound_persisted["error"]["message"].as_str().unwrap_or("").contains("QUERY_CAPABILITY_UNAVAILABLE"),
        "{step_bound_persisted}"
    );

    let mut_err = c.call("query.call", json!({ "operation": "probe.mutate", "arguments": {} }), |_| json!(null));
    assert!(mut_err["error"]["message"].as_str().unwrap_or("").contains("ephemeral-read-only"), "{mut_err}");

    // a read-only query cannot release a provider registration (the release runs in the caller's
    // execution context, not the registrant's), a command can
    let listed = |c: &mut LineRpc<_, _>, name: &str| {
        let providers = c.call("query.providers", json!({}), |_| json!(null));
        providers["result"]["data"].as_array().unwrap().iter().any(|p| p["name"] == name)
    };
    let revoke = c.call("query.call", json!({ "operation": "probe.unregister", "arguments": {} }), |_| json!(null));
    assert!(revoke["error"]["message"].as_str().unwrap_or("").contains("ephemeral-read-only"), "{revoke}");
    assert!(listed(&mut c, "probe-mut"), "a refused release keeps the provider");
    // nor register one
    let late = c.call("query.call", json!({ "operation": "probe.register", "arguments": {} }), |_| json!(null));
    assert!(late["error"]["message"].as_str().unwrap_or("").contains("ephemeral-read-only"), "{late}");
    assert!(!listed(&mut c, "probe-late"), "a refused registration adds no provider");

    let act = c.call("query.call", json!({ "operation": "probe.activity", "arguments": {} }), |_| json!(null));
    assert_eq!(act["result"]["version"], 1, "{act}");
    assert_eq!(act["result"]["busy"], false, "{act}");
    assert!(act["result"]["session_id"].as_str().is_some_and(|s| !s.is_empty()), "{act}");
    assert_eq!(act["result"]["extra"]["probe"]["ok"], true, "{act}");

    c.call("commands.run", json!({ "line": "/probe-release" }), |_| json!(null));
    assert!(!listed(&mut c, "probe-mut"), "a command releases the provider");
    c.call("commands.run", json!({ "line": "/probe-register" }), |_| json!(null));
    assert!(listed(&mut c, "probe-late"), "a command registers a provider");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[test]
fn query_contract_validates_params_wraps_providers_and_preserves_error_codes() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(home.join("config/plugins/query-cursor-probe")).unwrap();
    std::fs::write(
        home.join("config/plugins/query-cursor-probe/init.lua"),
        r#"
return {
	name = "query-cursor-probe",
	inject = { "query" },
	apply = function(ctx)
		ctx.query:register("cursor-probe", {
			source = { capability = "in-process" },
			operations = {
				["probe.page"] = function(req)
					if req.cursor == "p2" then
						return { data = { "two" } }
					end
					return { data = { "one" }, next_cursor = "p2" }
				end,
				["probe.retired_page"] = function()
					return { data = { "old" }, cursor = "legacy" }
				end,
			},
		})
	end,
}
"#,
    )
    .unwrap();
    std::fs::write(home.join("config/init.lua"), "mare.setup { model = \"faux/echo\" }\n").unwrap();
    let script = dir.path().join("faux.json");
    std::fs::write(&script, "[]").unwrap();

    let mut child = mare_cmd()
        .args(["-C", work.to_str().unwrap(), "--yolo", "--rpc"])
        .env("MARE_HOME", &home)
        .env("MARE_FAUX_SCRIPT", &script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));

    let providers = c.call("query.providers", json!({}), |_| json!(null));
    assert!(providers["result"]["data"].is_array(), "query.providers must return {{data}}: {providers}");

    let bad_args =
        c.call("query.call", json!({ "operation": "session.search", "arguments": {}, "extra": true }), |_| json!(null));
    assert_eq!(bad_args["error"]["data"]["code"], json!("invalid_arguments"), "{bad_args}");

    let missing_op = c.call("query.call", json!({ "operation": "no.such.op", "arguments": {} }), |_| json!(null));
    assert_eq!(missing_op["error"]["data"]["code"], json!("unavailable"), "{missing_op}");

    let stale_cursor = c.call(
        "query.call",
        json!({ "operation": "session.search", "arguments": { "query": "x", "cursor": "not-json" } }),
        |_| json!(null),
    );
    assert_eq!(stale_cursor["error"]["data"]["code"], json!("query.stale_cursor"), "{stale_cursor}");

    let p1 = c.call("query.call", json!({ "operation": "probe.page", "arguments": {} }), |_| json!(null));
    assert!(p1["result"].get("cursor").is_none(), "query.call must return next_cursor, not cursor: {p1}");
    let next_cursor = p1["result"]["next_cursor"].as_str().unwrap_or_else(|| panic!("{p1}")).to_string();
    let p2 = c.call("query.call", json!({ "operation": "probe.page", "arguments": { "cursor": next_cursor } }), |_| {
        json!(null)
    });
    assert_eq!(p2["result"]["data"], json!(["two"]), "{p2}");
    assert!(p2["result"].get("next_cursor").is_none(), "{p2}");

    let retired = c.call("query.call", json!({ "operation": "probe.retired_page", "arguments": {} }), |_| json!(null));
    assert_eq!(retired["error"]["data"]["code"], "invalid_result", "{retired}");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[tokio::test]
async fn lua_query_call_accepts_only_cancel_callbacks_including_nil() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        // The service guard checks the same Lua callback contract as other callers.
        global(&h, "Q", h.service_table("query").unwrap());
        exec(
            &h,
            r#"
            Q:register("callback-form-probe", {
                source = { capability = "in-process" },
                operations = { ["probe.callback_form"] = function(_, opts)
                    assert(opts.cancel and not opts.cancel:is_cancelled())
                    return {}
                end },
            })
            local token = mare.task.token()
            local calls = 0
            Q:call("probe.callback_form", {}, { cancel = function()
                calls = calls + 1
                return token
            end })
            assert(calls == 1 and not token:is_cancelled(), "callback token must remain owned by caller")
            local ok, err = pcall(function()
                return Q:call("probe.callback_form", {}, { cancel = function() return nil end })
            end)
            assert(ok, "a cancellation callback may return nil: " .. tostring(err))
            local accepted_token = pcall(function()
                return Q:call("probe.callback_form", {}, { cancel = token })
            end)
            assert(not accepted_token, "a direct cancellation token must not be accepted")
            "#,
        )
        .await;
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn direct_lua_query_uses_ephemeral_read_only_context_at_mare_cwd() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        global(&h, "Q", h.service_table("query").unwrap());
        exec(
            &h,
            r#"
            Q:register("sandbox-context-probe", {
                source = { capability = "in-process" },
                operations = { ["probe.context"] = function()
                    local current = assert(mare.exec.current(), "query needs an execution context")
                    local mutation_allowed = pcall(mare.exec.check_mutation, "query probe")
                    return { cwd = current.cwd, lifetime = current.lifetime, mutation_allowed = mutation_allowed }
                end },
            })
            assert(mare.exec.current() == nil, "probe must start outside an execution context")
            local result = Q:call("probe.context", {})
            assert(result.cwd == mare.cwd, "query must use mare.cwd without an outer context")
            assert(result.lifetime == "ephemeral-read-only", "query must use an ephemeral read-only lifetime")
            assert(not result.mutation_allowed, "query must refuse mutations")
            "#,
        )
        .await;
        h.shutdown().await;
    })
    .await;
}

fn spawn_query_probe_rpc(
    dir: &std::path::Path,
    plugin_source: &str,
) -> (std::process::Child, LineRpc<BufReader<std::process::ChildStdout>, std::process::ChildStdin>) {
    let home = dir.join("home");
    let work = dir.join("work");
    let plug = home.join("config/plugins/query-rpc-probe");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&plug).unwrap();
    std::fs::write(plug.join("init.lua"), plugin_source).unwrap();
    let script = dir.join("faux.json");
    std::fs::write(&script, "[]").unwrap();
    std::fs::write(home.join("config/init.lua"), "mare.setup { model = \"faux/echo\" }\n").unwrap();

    let mut child = mare_cmd()
        .args(["-C", work.to_str().unwrap(), "--yolo", "--rpc"])
        .env("MARE_HOME", &home)
        .env("MARE_FAUX_SCRIPT", &script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    (child, c)
}

#[test]
fn remote_query_call_cancel_cancels_provider_token_and_clears_active() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, mut c) = spawn_query_probe_rpc(
        dir.path(),
        r#"
return {
	name = "query-rpc-probe",
	inject = { "query", "commands" },
	apply = function(ctx)
		local weak = setmetatable({}, { __mode = "v" })
		local captured_token
		local started_tx, started_rx = mare.task.channel()
		ctx.query:register("probe-cancel", {
			source = { capability = "in-process" },
			operations = {
				["probe.wait_cancel"] = function(_, opts)
					captured_token = opts.cancel
					weak.token = opts.cancel
					started_tx:send(true)
					opts.cancel:wait()
					return {}
				end,
				["probe.inspect_cancel"] = function()
					local was_cancelled = captured_token ~= nil and captured_token:is_cancelled()
					captured_token = nil
					collectgarbage("collect")
					collectgarbage("collect")
					return {
						was_cancelled = was_cancelled,
						active_cleared = weak.token == nil,
					}
				end,
			},
		})
		ctx.commands:register("probe-await-cancel-start", {
			run = function()
				assert(started_rx:recv(), "probe.wait_cancel never started")
			end,
		})
	end,
}
"#,
    );

    let cancel_req = c.request("query.call", json!({ "operation": "probe.wait_cancel", "arguments": {} }));
    let start_cmd = c.call("commands.run", json!({ "line": "/probe-await-cancel-start" }), |_| json!(null));
    assert!(start_cmd.get("error").is_none(), "{start_cmd}");
    c.notify("$/cancelRequest", json!({ "id": cancel_req }));
    let cancelled_reply = c.wait(cancel_req, |_| json!(null));
    assert_eq!(cancelled_reply["error"]["data"]["code"], json!("cancelled"), "{cancelled_reply}");

    let inspect =
        c.call("query.call", json!({ "operation": "probe.inspect_cancel", "arguments": {} }), |_| json!(null));
    assert_eq!(inspect["result"]["was_cancelled"], json!(true), "{inspect}");
    assert_eq!(inspect["result"]["active_cleared"], json!(true), "{inspect}");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[test]
fn remote_query_call_returns_provider_changed_when_unregistered_mid_call() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, mut c) = spawn_query_probe_rpc(
        dir.path(),
        r#"
return {
	name = "query-rpc-probe",
	inject = { "query", "commands" },
	apply = function(ctx)
		local started_tx, started_rx = mare.task.channel()
		local unblock_tx, unblock_rx = mare.task.channel()
		local saw_drop_cancel = false
		local release_replace
		release_replace = ctx.query:register("probe-replace", {
			source = { capability = "in-process" },
			operations = {
				["probe.block_replace"] = function(_, opts)
					started_tx:send(true)
					assert(unblock_rx:recv(), "unblock signal lost")
					saw_drop_cancel = opts.cancel:is_cancelled()
					return { ok = true }
				end,
			},
		})
		ctx.query:register("probe-inspector", {
			source = { capability = "in-process" },
			operations = {
				["probe.inspect_drop"] = function()
					return { saw_drop_cancel = saw_drop_cancel }
				end,
			},
		})
		ctx.commands:register("probe-await-block-start", {
			run = function()
				assert(started_rx:recv(), "probe.block_replace never started")
			end,
		})
		ctx.commands:register("probe-drop-and-unblock", {
			run = function()
				release_replace()
				unblock_tx:send(true)
			end,
		})
	end,
}
"#,
    );

    let replace_req = c.request("query.call", json!({ "operation": "probe.block_replace", "arguments": {} }));
    let block_started = c.call("commands.run", json!({ "line": "/probe-await-block-start" }), |_| json!(null));
    assert!(block_started.get("error").is_none(), "{block_started}");
    let dropped = c.call("commands.run", json!({ "line": "/probe-drop-and-unblock" }), |_| json!(null));
    assert!(dropped.get("error").is_none(), "{dropped}");
    let changed_reply = c.wait(replace_req, |_| json!(null));
    assert_eq!(changed_reply["error"]["data"]["code"], json!("query.provider_changed"), "{changed_reply}");

    let inspect = c.call("query.call", json!({ "operation": "probe.inspect_drop", "arguments": {} }), |_| json!(null));
    assert_eq!(inspect["result"]["saw_drop_cancel"], json!(true), "{inspect}");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

// Reproduces mare-plugins tests/session-search-rpc.py:152-161: filesystem writes and network
// requests rejected inside `query.call`'s ephemeral-read-only sandbox must surface as Coded
// `denied` instead of being redacted to RPC `-32603` (`internal`).
#[test]
fn query_call_sandbox_denials_surface_as_coded_denied_errors() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, mut c) = spawn_query_probe_rpc(
        dir.path(),
        r#"
return {
	name = "query-rpc-probe",
	inject = { "query" },
	apply = function(ctx)
		ctx.query:register("probe-sandbox", {
			source = { capability = "in-process" },
			operations = {
				["probe.write"] = function(req)
					mare.fs.write(req.path, "blocked")
					return {}
				end,
				["probe.network"] = function(req)
					mare.http.request({ url = req.url, method = "GET" })
					return {}
				end,
			},
		})
	end,
}
"#,
    );

    let forbidden = dir.path().join("work/query-must-not-write.txt");
    for (operation, arguments) in [
        ("probe.write", json!({ "path": forbidden })),
        ("probe.network", json!({ "url": "http://127.0.0.1:9/no-network" })),
    ] {
        let resp = c.call("query.call", json!({ "operation": operation, "arguments": arguments }), |_| json!(null));
        assert_eq!(resp["error"]["data"]["code"], json!("denied"), "{operation}: {resp}");
        let msg = resp["error"]["message"].as_str().unwrap_or("");
        assert!(msg.contains("denied") && msg.contains("ephemeral-read-only"), "{operation}: {resp}");
    }
    assert!(!forbidden.exists(), "forbidden write must not create file");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[test]
fn b18b_session_history_contract_renames_drops_legacy_methods_and_supports_snake_case_rpc() {
    let home = tempfile::tempdir().unwrap();
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let canon_work = dunce::canonicalize(&work).unwrap();
    let sdir = home.path().join("state/sessions").join(mare_store::cwd_slug(&canon_work));

    let denied_path = write_persisted_session(
        &sdir,
        "2026-01-01T00-00-00Z_b18b-denied",
        &[
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"b18b-denied","cwd":canon_work,"created":1000}),
            json!({"type":"message","id":"d1","timestamp":1010,"message":{"role":"user","content":"secret b18b needle"}}),
        ],
    );
    write_persisted_session(
        &sdir,
        "2026-01-02T00-00-00Z_b18b-root",
        &[
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"b18b-root","cwd":canon_work,"created":2000}),
            json!({"type":"name","name":"B18b Root"}),
            json!({"type":"message","id":"r1","timestamp":2010,"message":{"role":"user","content":"root b18b needle"}}),
        ],
    );
    let large_payload = format!("b18b oversize {}", "z".repeat(70_000));
    write_persisted_session(
        &sdir,
        "2026-01-03T00-00-00Z_b18b-child",
        &[
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"b18b-child","cwd":canon_work,"created":3000,"parent_session":"b18b-root"}),
            json!({"type":"name","name":"B18b Child"}),
            json!({"type":"message","id":"c0","timestamp":3005,"message":{"role":"user","content":"compacted b18b needle"}}),
            json!({"type":"compaction","id":"ccmp","parent":"c0","timestamp":3008,"summary":"compacted","first_kept":"ccmp"}),
            json!({"type":"message","id":"c1","parent":"ccmp","timestamp":3010,"message":{"role":"user","content":"child b18b marker"}}),
            json!({"type":"message","id":"clarge","parent":"c1","timestamp":3020,"message":{"role":"user","content":large_payload}}),
        ],
    );

    let cfg_dir = home.path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("init.lua"),
        format!("mare.setup {{ sandbox = {{ deny_read = {{ {:?} }} }} }}\n", denied_path.to_string_lossy()),
    )
    .unwrap();
    let faux_path = home.path().join("faux.json");
    std::fs::write(&faux_path, "[]").unwrap();

    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux_path)
        .current_dir(&work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

    let init = c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let advertised: Vec<&str> =
        init["result"]["capabilities"]["methods"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    for m in ["session.search", "session.search_items", "session.get_item", "session.trace", "session.trace_item"] {
        assert!(advertised.contains(&m), "missing contract method {m} in {advertised:?}");
    }
    for legacy in [
        "session.search_sessions",
        "session.search_events",
        "session.read_event",
        "session.trace_session",
        "session.trace_event",
    ] {
        assert!(!advertised.contains(&legacy), "legacy {legacy} still advertised");
        let missing = c.call(legacy, json!({}), |_| json!(null));
        assert_eq!(missing["error"]["code"], -32601, "legacy {legacy} must be method_not_found: {missing}");
    }

    let searched = c.call(
        "session.search",
        json!({ "title_query": "B18b Child", "sort_key": "updated_at", "sort_direction": "desc" }),
        |_| json!(null),
    );
    let hits = searched["result"]["hits"].as_array().unwrap_or_else(|| panic!("{searched}"));
    assert_eq!(hits.len(), 1, "{searched}");
    assert_eq!(hits[0]["session_id"], "b18b-child", "{searched}");
    assert!(!searched.to_string().contains("b18b-denied"), "deny_read leaked: {searched}");

    let missing_sid = c.call("session.search_items", json!({ "query": "marker" }), |_| json!(null));
    assert_eq!(missing_sid["error"]["code"], -32602, "{missing_sid}");

    let items = c.call(
        "session.search_items",
        json!({ "session_id": "b18b-child", "query": "child b18b marker", "event_filters": { "surfaces": ["current"] } }),
        |_| json!(null),
    );
    let item_hits = items["result"]["hits"].as_array().unwrap_or_else(|| panic!("{items}"));
    assert_eq!(item_hits.len(), 1, "{items}");
    let item_id = item_hits[0]["event_id"].as_str().unwrap().to_string();

    let got = c.call("session.get_item", json!({ "item_id": item_id, "before": 1 }), |_| json!(null));
    assert!(got["result"]["event"].is_object(), "{got}");
    assert_eq!(got["result"]["session_id"], "b18b-child", "{got}");
    assert_eq!(got["result"]["neighbors"].as_array().unwrap().len(), 1, "{got}");

    let via_services = c.call(
        "services.call",
        json!({ "service": "session", "method": "search_items", "arguments": { "session_id": "b18b-child", "query": "b18b oversize" } }),
        |_| json!(null),
    );
    let large_id = via_services["result"]["hits"][0]["event_id"].as_str().unwrap().to_string();
    let chunked =
        c.call("session.get_item", json!({ "item_id": large_id, "offset": 0, "max_bytes": 1024 }), |_| json!(null));
    assert!(chunked["result"]["chunk"].is_string(), "{chunked}");
    assert!(chunked["result"]["next_offset"].is_u64(), "{chunked}");

    let st = c.call("session.trace", json!({ "session_id": "b18b-root" }), |_| json!(null));
    assert_eq!(st["result"]["descendants"][0]["session"]["session_id"], "b18b-child", "{st}");

    let et = c.call("session.trace_item", json!({ "session_id": "b18b-child", "seq": 2 }), |_| json!(null));
    assert_eq!(et["result"]["surface"], "shadowed", "{et}");
    assert_eq!(et["result"]["replaced_by"], 3, "{et}");

    // Contract error coding over RPC (never masked as -32603 `internal`):
    let missing_items =
        c.call("session.search_items", json!({ "session_id": "b18b-missing", "query": "b18b" }), |_| json!(null));
    assert_ne!(missing_items["error"]["code"], -32603, "{missing_items}");
    assert_eq!(missing_items["error"]["data"]["code"], "unavailable", "{missing_items}");

    let empty_q = c.call("session.search", json!({ "query": "   " }), |_| json!(null));
    assert_ne!(empty_q["error"]["code"], -32603, "{empty_q}");
    assert_eq!(empty_q["error"]["data"]["code"], "invalid_arguments", "{empty_q}");

    let bad_cursor = c.call("session.search", json!({ "query": "b18b", "cursor": "not-base64!" }), |_| json!(null));
    assert_ne!(bad_cursor["error"]["code"], -32603, "{bad_cursor}");
    assert_eq!(bad_cursor["error"]["data"]["code"], "invalid_arguments", "{bad_cursor}");

    let bad_item = c.call("session.get_item", json!({ "item_id": "bad-token" }), |_| json!(null));
    assert_ne!(bad_item["error"]["code"], -32603, "{bad_item}");
    assert_eq!(bad_item["error"]["data"]["code"], "invalid_arguments", "{bad_item}");

    let missing_trace = c.call("session.trace", json!({ "session_id": "b18b-missing" }), |_| json!(null));
    assert_ne!(missing_trace["error"]["code"], -32603, "{missing_trace}");
    assert_eq!(missing_trace["error"]["data"]["code"], "unavailable", "{missing_trace}");

    let bad_seq = c.call("session.trace_item", json!({ "session_id": "b18b-child", "seq": 0 }), |_| json!(null));
    assert_ne!(bad_seq["error"]["code"], -32603, "{bad_seq}");
    assert_eq!(bad_seq["error"]["data"]["code"], "invalid_arguments", "{bad_seq}");

    let oob_seq = c.call("session.trace_item", json!({ "session_id": "b18b-child", "seq": 9999 }), |_| json!(null));
    assert_ne!(oob_seq["error"]["code"], -32603, "{oob_seq}");
    assert_eq!(oob_seq["error"]["data"]["code"], "unavailable", "{oob_seq}");

    // Mutate `b18b-child` on disk so previous item_id / event_id generation becomes stale (`stale_session`).
    let child_path = sdir.join("2026-01-03T00-00-00Z_b18b-child.jsonl");
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().append(true).open(&child_path).unwrap();
        writeln!(
            f,
            "{}",
            json!({"type":"message","id":"c4","parent":"c3","timestamp":3040,"message":{"role":"user","content":"mutated tail"}})
        )
        .unwrap();
    }
    let stale_item = c.call("session.get_item", json!({ "item_id": item_id }), |_| json!(null));
    assert_ne!(stale_item["error"]["code"], -32603, "{stale_item}");
    assert_eq!(stale_item["error"]["data"]["code"], "stale_session", "{stale_item}");

    let stale_trace = c.call("session.trace_item", json!({ "event_id": item_id }), |_| json!(null));
    assert_ne!(stale_trace["error"]["code"], -32603, "{stale_trace}");
    assert_eq!(stale_trace["error"]["data"]["code"], "stale_session", "{stale_trace}");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[tokio::test]
async fn b18b_session_history_lua_proxy_works_on_host_and_confines_tools() {
    local(async {
        let env = TestEnv::new().await;
        let canon_cwd = dunce::canonicalize(&env.cwd).unwrap();
        let sdir = env.home.path().join("state/sessions").join(mare_store::cwd_slug(&canon_cwd));
        let denied_path = write_persisted_session(
            &sdir,
            "2026-01-01T00-00-00Z_lua-denied",
            &[
                json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"lua-denied","cwd":canon_cwd,"created":1000}),
                json!({"type":"message","id":"ld1","timestamp":1010,"message":{"role":"user","content":"hidden lua needle"}}),
            ],
        );
        let host_only_path = write_persisted_session(
            &sdir,
            "2026-01-01T12-00-00Z_lua-host-only",
            &[
                json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"lua-host-only","cwd":canon_cwd,"created":1500}),
                json!({"type":"message","id":"lho1","timestamp":1510,"message":{"role":"user","content":"host only lua needle"}}),
            ],
        );
        write_persisted_session(
            &sdir,
            "2026-01-02T00-00-00Z_lua-allowed",
            &[
                json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"lua-allowed","cwd":canon_cwd,"created":2000}),
                json!({"type":"name","name":"Allowed Session"}),
                json!({"type":"message","id":"la1","timestamp":2010,"message":{"role":"user","content":"visible lua needle"}}),
            ],
        );

        let plug = env.config_dir().join("plugins/b18b-lua-probe.lua");
        std::fs::create_dir_all(plug.parent().unwrap()).unwrap();
        std::fs::write(
            plug,
            format!(
                r#"return {{
                name = "b18b-lua-probe",
                inject = {{ "session", "tools", "policy" }},
                apply = function(ctx)
                    local tool_denied = {tool_denied}
                    ctx.policy:voter("tool/before", function(call)
                        if call.name == "b18b_probe_tool" then
                            return {{
                                decision = "allow",
                                sandbox = {{
                                    level = "read-only",
                                    network = true,
                                    deny_read = {{ tool_denied }},
                                    accept_partial = {{ "fs_deny_read" }},
                                }},
                            }}
                        end
                    end)
                    mare._b18b_host_check = function()
                        local s = ctx.session:search({{ query = "lua needle" }})
                        local items = ctx.session:search_items({{ session_id = "lua-allowed", query = "visible lua" }})
                        local item = ctx.session:get_item({{ item_id = items.hits[1].event_id }})
                        local ts = ctx.session:trace("lua-allowed")
                        local ti = ctx.session:trace_item({{ event_id = items.hits[1].event_id }})
                        return {{
                            search_count = #s.hits,
                            search_sids = (function()
                                local ids = {{}}
                                for _, h in ipairs(s.hits) do ids[#ids + 1] = h.session_id end
                                return table.concat(ids, ",")
                            end)(),
                            item_sid = item.session_id,
                            trace_sid = ts.target.session_id,
                            ti_sid = ti.session_id,
                        }}
                    end
                    ctx.tools:register("b18b_probe_tool", {{
                        side_effect = "read",
                        description = "probe session history under tool sandbox",
                        parameters = {{ type = "object" }},
                        execute = function()
                            local s = ctx.session:search({{ query = "lua needle" }})
                            mare._b18b_tool_report = {{
                                count = #s.hits,
                                sid = s.hits[1] and s.hits[1].session_id or "",
                            }}
                            return {{ content = "ok" }}
                        end,
                    }})
                end,
            }}"#,
                tool_denied = serde_json::to_string(&host_only_path.to_string_lossy()).unwrap()
            ),
        )
        .unwrap();

        let h = env
            .host()
            .user_plugins()
            .faux(json!([
                { "tool_calls": [{ "id": "call_b1", "name": "b18b_probe_tool", "arguments": {} }] },
                { "text": "probe done" }
            ]))
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            &format!(
                r#"mare.proc.sandbox.set_current({{
                    level = "read-only",
                    network = true,
                    deny_read = {{ {} }},
                    accept_partial = {{ "fs_deny_read" }},
                }})"#,
                serde_json::to_string(&denied_path.to_string_lossy()).unwrap()
            ),
        )
        .await;

        let (sc, ssids, isid, tsid, tisid): (usize, String, String, String, String) = eval(
            &h,
            "local r = mare._b18b_host_check(); return r.search_count, r.search_sids, r.item_sid, r.trace_sid, r.ti_sid",
        )
        .await;
        assert_eq!((sc, isid.as_str(), tsid.as_str(), tisid.as_str()), (2, "lua-allowed", "lua-allowed", "lua-allowed"));
        assert!(ssids.contains("lua-allowed") && ssids.contains("lua-host-only"), "{ssids}");
        assert!(!ssids.contains("lua-denied"), "{ssids}");

        let prompt_res = h.prompt("run probe tool", json!({})).await.unwrap();
        assert_eq!(prompt_res["text"], "probe done", "{prompt_res}");
        let tr = tool_results(&h).await;
        let (has_report, tool_count, tool_sid): (bool, usize, String) = eval(
            &h,
            "local r = mare._b18b_tool_report; if not r then return false, 0, '' end; return true, r.count, r.sid",
        )
        .await;
        assert!(has_report, "probe tool did not populate _b18b_tool_report; tool_results={tr}");
        assert_eq!((tool_count, tool_sid.as_str()), (1, "lua-allowed"));

        h.shutdown().await;
    })
    .await;
}
