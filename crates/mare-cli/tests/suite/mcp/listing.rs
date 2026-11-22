//! Tool listing: pagination, names, status, the CLI list and direct tools.

use super::*;

/// tools/list is bounded: an endless cursor stops after 16 pages, and a list that never
/// answers fails within the startup timeout instead of hanging.
#[tokio::test]
async fn mcp_tools_list_is_capped_at_16_pages_and_bounded_by_the_startup_timeout() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "pages");
        let h = env.host().builtins(&["mcp"]).no_session().build().await;
        global(
            &h,
            "SPEC",
            mare_shared::lua::json_to_lua(h.lua(), &with(fake.entry(json!({ "pages": true })), json!({ "name": "p" })))
                .unwrap(),
        );
        let n: i64 = eval(&h, "local c = mare.mcp.connect(SPEC); local n = #c:tools(); c:close(); return n").await;
        assert_eq!(n, 16, "one tool per page, 16 pages");
        assert_eq!(fake.count("tools/list"), 16);

        let slow = Fake::new(&env, "slow");
        let spec = with(slow.entry(json!({ "list_delay": 30 })), json!({ "name": "s", "timeout_ms": 400 }));
        global(&h, "SPEC", mare_shared::lua::json_to_lua(h.lua(), &spec).unwrap());
        let t0 = std::time::Instant::now();
        let err: String =
            eval(&h, "local ok, e = pcall(mare.mcp.connect, SPEC); assert(not ok); return tostring(e)").await;
        assert!(err.contains("did not initialize within 400ms"), "{err}");
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "bounded by the timeout");
        h.shutdown().await;
    })
    .await
}

/// Tool names: too long or colliding names get a short hash suffix; two servers whose names
/// sanitize alike are an error — the second never shadows the first.
#[tokio::test]
async fn mcp_tool_names_are_hashed_and_colliding_servers_rejected() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "names");
        let long = "x".repeat(80);
        let entry = fake.entry(json!({ "tools": ["echo", "a.b", "a_b", long] }));
        let cfg = servers(json!({
            "a-b": with(entry.clone(), json!({ "tier": "direct" })),
            "a_b": with(entry, json!({ "tier": "direct" })),
        }));
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);
        wait_until(15, "the a-b tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('mcp__a-b__echo') ~= nil").await }
        })
        .await;
        let names: Vec<String> = eval(
            &h,
            r#"local out = {}
               for _, d in ipairs(T:list()) do if d.name:match("^mcp__") then out[#out + 1] = d.name end end
               table.sort(out) return out"#,
        )
        .await;
        assert_eq!(names.len(), 4, "{names:?}");
        assert!(names.iter().all(|n| n.len() <= 64 && n.starts_with("mcp__a-b__")), "{names:?}");
        let hashed: Vec<&String> = names.iter().filter(|n| n.as_str() != "mcp__a-b__echo").collect();
        assert!(hashed.iter().all(|n| n.rsplit('_').next().unwrap().len() == 8), "hash suffixes: {hashed:?}");
        let out: String = eval(
            &h,
            r#"local req = { action = "list", lines = {}, code = 0 }
               C.cordis:get("bus"):emit("mcp/cli", req) return table.concat(req.lines, "\n")"#,
        )
        .await;
        assert!(out.contains("a_b") && out.contains("collides with a-b"), "{out}");
        assert_eq!(fake.count("start"), 1, "the rejected server never starts");
        h.shutdown().await;
    })
    .await
}

/// The `mcp` service's status(): one row per server with state, tier, transport, tool count
/// and the last error, without connecting anything itself (deferred servers stay idle).
#[tokio::test]
async fn mcp_service_status_reports_state_tools_and_last_error() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "status");
        let cfg = servers(json!({
            "ok": with(fake.entry(json!({ "tools": ["echo", "crash"] })), json!({ "tier": "direct" })),
            "broken": { "command": "/nonexistent/mare-mcp-server", "tier": "direct" },
            "lazy": fake.entry(json!({})),
        }));
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        global(&h, "M", h.service_table("mcp").unwrap());
        wait_until(15, "both direct servers settle", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"local by = {}
                       for _, s in ipairs(M:list_servers().data) do by[s.name] = s end
                       return by.ok.state == "connected" and by.broken.state == "error""#,
                )
                .await
            }
        })
        .await;
        let (rows, ok, broken, lazy): (String, String, String, String) = eval(
            &h,
            r#"local st = M:list_servers()
               local by, names = {}, {}
               for _, s in ipairs(st.data) do by[s.name] = s names[#names + 1] = s.name end
               local function row(s)
                 return table.concat({ s.state, s.tier, s.transport, tostring(s.tools), tostring(s.error ~= nil) }, " ")
               end
               return table.concat(names, ","), row(by.ok), row(by.broken), row(by.lazy)"#,
        )
        .await;
        assert_eq!(rows, "broken,lazy,ok", "sorted like /mcp");
        assert_eq!(ok, "connected direct stdio 2 false");
        assert_eq!(broken, "error direct stdio 0 true");
        assert_eq!(lazy, "idle deferred stdio 0 false");
        assert_eq!(fake.count("start"), 1, "status() never connected the deferred server");
        h.shutdown().await;
    })
    .await
}

/// `mare mcp list` (the binary): connects to the user's servers and prints their state.
#[test]
fn mcp_cli_list_prints_servers() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let log = home.path().join("srv.log");
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    let entry = json!({ "command": fake_mcp_bin(), "args": ["scripted", json!({ "log": log }).to_string()] });
    std::fs::write(home.path().join("config/mcp.json"), json!({ "mcpServers": { "cli": entry } }).to_string()).unwrap();
    let out = mare_cmd().args(["mcp", "list"]).current_dir(work.path()).env("MARE_HOME", home.path()).run_output();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("cli") && text.contains("connected") && text.contains("1 tools"), "{text}");
}

/// A deferred server's tools overridden to `direct` are declared once the background connect
/// finishes (no send-time wait, SPEC §3.2.1; no cached list here), the rest stay deferred.
#[tokio::test]
async fn mcp_direct_tools_of_a_deferred_server_are_declared_at_startup() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "mixed");
        let entry = with(fake.entry(json!({ "tools": ["echo", "other"] })), json!({ "tools": { "echo": "direct" } }));
        let h = env.host().builtins(&["mcp"]).config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        let (echo, other): (bool, bool) = eval(
            &h,
            r#"C.cordis:get("bus"):emit("request/prepare", {})
               local deadline = mare.task.clock() + 10000
               while not T:get('mcp__fake__echo') and mare.task.clock() < deadline do mare.task.sleep(25) end
               return T:get('mcp__fake__echo') ~= nil, T:get('mcp__fake__other') ~= nil"#,
        )
        .await;
        assert!(echo && !other, "echo declared, other deferred");
        h.shutdown().await;
    })
    .await
}
