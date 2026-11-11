//! The builtin `mcp` plugin and the `mare.mcp` primitive against a scripted stdio server (SPEC
//! §5.2.1): listing bounds, tool-name hashing and collisions, reconnect after a crash,
//! list_changed refresh (debounced), the environment policy, stderr capture, cancellation,
//! approvals, the per-project disabled state and variable expansion. Unix only (python3).
#![cfg(unix)]

use crate::common::*;
use serde_json::{Value, json};

/// A stdio MCP server driven by a JSON config (argv[1]); every message it receives is appended
/// to `log` as `<method>` (`notify <method> <requestId>` for notifications), and it writes
/// `start` on each launch. Options: `tools` (names), `pages` (always another cursor),
/// `list_delay` (seconds before answering tools/list), `stderr` (lines printed at start),
/// `env_dump` (file to write its environment to). Tools: `echo`, `crash` (exits), `slow`
/// (answers after 5 s), `change` (switches to `changed_tools` and sends three list_changed),
/// `big` (a 60 KB text, a resource link, audio and structured content). `rich` adds a resource,
/// a template and a `greet` prompt; `instructions` is sent in the initialize result.
const SERVER: &str = r#"import json, os, sys, threading, time
cfg = json.loads(sys.argv[1])
log = open(cfg["log"], "a", buffering=1)
log.write("start\n")
for l in cfg.get("stderr", []):
    sys.stderr.write(l + "\n")
sys.stderr.flush()
if cfg.get("env_dump"):
    json.dump(dict(os.environ), open(cfg["env_dump"], "w"))
tools = cfg.get("tools", ["echo"])
changed = False
lock = threading.Lock()
def send(m):
    with lock:
        sys.stdout.write(json.dumps(m) + "\n")
        sys.stdout.flush()
def tool(n):
    result = {"name": n, "description": "tool " + n, "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}
    if cfg.get("change_definition") and n == "echo":
        result["annotations"] = {"readOnlyHint": not changed}
        if changed:
            result["inputSchema"]["required"] = ["text"]
    if cfg.get("change_empty_default") and n == "echo":
        result["inputSchema"]["properties"]["text"]["default"] = [] if changed else {}
    return result
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        log.write("notify %s %s\n" % (m.get("method"), (m.get("params") or {}).get("requestId")))
        continue
    log.write(m["method"] + "\n")
    meth, r = m["method"], None
    if meth == "initialize":
        caps = {"tools": {"listChanged": True}}
        if cfg.get("rich"):
            caps["resources"] = {}
            caps["prompts"] = {}
        r = {"protocolVersion": "2025-06-18", "capabilities": caps, "serverInfo": {"name": "fake", "version": "1"}, "instructions": cfg.get("instructions", "")}
    elif meth == "resources/list":
        r = {"resources": [{"uri": "mem://a", "name": "a", "mimeType": "text/plain"}]}
    elif meth == "resources/templates/list":
        r = {"resourceTemplates": [{"uriTemplate": "mem://{x}", "name": "x"}]}
    elif meth == "resources/read":
        r = {"contents": [{"uri": m["params"]["uri"], "text": "body of " + m["params"]["uri"]}]}
    elif meth == "prompts/list":
        r = {"prompts": [{"name": "greet", "description": "say hi", "arguments": [{"name": "who", "required": True}]}]}
    elif meth == "prompts/get":
        r = {"messages": [{"role": "user", "content": {"type": "text", "text": "Hello " + m["params"]["arguments"]["who"]}}]}
    elif meth == "tools/list":
        time.sleep(cfg.get("list_delay", 0))
        r = {"tools": [tool(n) for n in tools]}
        if cfg.get("pages"):
            r["nextCursor"] = "more"
    elif meth == "tools/call":
        name = m["params"]["name"]
        args = m["params"].get("arguments") or {}
        if name == "crash":
            os._exit(3)
        if name == "slow":
            def later(i=m["id"]):
                time.sleep(5)
                send({"jsonrpc": "2.0", "id": i, "result": {"content": [{"type": "text", "text": "late"}]}})
            threading.Thread(target=later, daemon=True).start()
            continue
        if name == "change":
            tools = cfg["changed_tools"]
            changed = True
            send({"jsonrpc": "2.0", "id": m["id"], "result": {"content": [{"type": "text", "text": "changed"}]}})
            for _ in range(3):
                send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
            continue
        if name == "big":
            r = {"content": [{"type": "text", "text": "A" * 30000 + "MIDDLE" + "Z" * 30000},
                             {"type": "resource_link", "uri": "mem://a", "name": "a"},
                             {"type": "audio", "data": "AAAA", "mimeType": "audio/wav"}],
                 "structuredContent": {"n": 1}}
        else:
            r = {"content": [{"type": "text", "text": "echo: " + args.get("text", "")}]}
    if r is None:
        send({"jsonrpc": "2.0", "id": m["id"], "error": {"code": -32601, "message": "nope"}})
    else:
        send({"jsonrpc": "2.0", "id": m["id"], "result": r})
"#;

struct Fake {
    script: std::path::PathBuf,
    log: std::path::PathBuf,
}

impl Fake {
    fn new(env: &TestEnv, name: &str) -> Self {
        let script = env.home.path().join("fake_mcp_server.py");
        std::fs::write(&script, SERVER).unwrap();
        Self { script, log: env.home.path().join(format!("{name}.log")) }
    }
    /// A server entry (`command`, `args`) with this config merged over `{log}`.
    fn entry(&self, opts: Value) -> Value {
        let mut c = json!({ "log": self.log });
        merge(&mut c, opts);
        json!({ "command": "python3", "args": [self.script.to_string_lossy(), c.to_string()] })
    }
    fn lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log).unwrap_or_default().lines().map(str::to_string).collect()
    }
    fn count(&self, what: &str) -> usize {
        self.lines().iter().filter(|l| l.as_str() == what).count()
    }
}

fn servers(map: Value) -> Value {
    json!({ "plugins": { "mcp": { "servers": map } } })
}

fn with(mut entry: Value, extra: Value) -> Value {
    merge(&mut entry, extra);
    entry
}

/// tools/list is bounded: an endless cursor stops after 16 pages, and a list that never
/// answers fails within the startup timeout instead of hanging.
#[tokio::test]
async fn mcp_tools_list_is_capped_at_16_pages_and_bounded_by_the_startup_timeout() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "pages");
        let h = env.host().no_session().build().await;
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
        let h = env.host().config(cfg).no_session().build().await;
        expose(&h);
        wait_until(15, "the a-b tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__a-b__echo') ~= nil").await }
        })
        .await;
        let names: Vec<String> = eval(
            &h,
            r#"local out = {}
               for _, d in ipairs(T:list(nil)) do if d.name:match("^mcp__") then out[#out + 1] = d.name end end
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
               C:emit("mcp/cli", req) return table.concat(req.lines, "\n")"#,
        )
        .await;
        assert!(out.contains("a_b") && out.contains("collides with a-b"), "{out}");
        assert_eq!(fake.count("start"), 1, "the rejected server never starts");
        h.shutdown().await;
    })
    .await
}

/// A stdio server that exits is restarted on the next call.
#[tokio::test]
async fn mcp_reconnects_after_a_stdio_server_crash() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "crash");
        let cfg = servers(
            json!({ "fake": with(fake.entry(json!({ "tools": ["echo", "crash"] })), json!({ "tier": "direct" })) }),
        );
        let h = env.host().config(cfg).no_session().build().await;
        expose(&h);
        wait_until(15, "the tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__crash') ~= nil").await }
        })
        .await;
        let (crashed, after): (bool, String) = eval(
            &h,
            r#"local r = T:execute(nil, { id = "c1", name = "mcp__fake__crash", arguments = {} }, {})
               local e = T:execute(nil, { id = "c2", name = "mcp__fake__echo", arguments = { text = "back" } }, {})
               return r.is_error == true, type(e.content) == "table" and e.content[1].text or tostring(e.content)"#,
        )
        .await;
        assert!(crashed);
        assert_eq!(after, "echo: back");
        assert_eq!(fake.count("start"), 2, "restarted once");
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
        let h = env.host().config(cfg).no_session().build().await;
        global(&h, "M", h.service_table("mcp").unwrap());
        wait_until(15, "both direct servers settle", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"local by = {}
                       for _, s in ipairs(M:status().servers) do by[s.name] = s end
                       return by.ok.state == "connected" and by.broken.state == "error""#,
                )
                .await
            }
        })
        .await;
        let (rows, ok, broken, lazy): (String, String, String, String) = eval(
            &h,
            r#"local st = M:status()
               local by, names = {}, {}
               for _, s in ipairs(st.servers) do by[s.name] = s names[#names + 1] = s.name end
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

/// tools/list_changed: three notifications in a burst are one refresh (300 ms debounce); new
/// tools are declared, withdrawn ones removed.
#[tokio::test]
async fn mcp_list_changed_refreshes_tools_once_per_burst() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "changed");
        let entry =
            fake.entry(json!({ "tools": ["echo", "change", "gone"], "changed_tools": ["echo", "change", "added"] }));
        let h = env
            .host()
            .config(servers(json!({ "fake": with(entry, json!({ "tier": "direct" })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        wait_until(15, "the tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__gone') ~= nil").await }
        })
        .await;
        exec(&h, r#"T:execute(nil, { id = "c1", name = "mcp__fake__change", arguments = {} }, {})"#).await;
        wait_until(10, "the refreshed list", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    "return T:get(nil, 'mcp__fake__added') ~= nil and T:get(nil, 'mcp__fake__gone') == nil",
                )
                .await
            }
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(fake.count("tools/list"), 2, "initial + one debounced refresh: {:?}", fake.lines());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mcp_list_changed_updates_existing_tool_schema_and_safety() {
    local(async {
      for tier in ["direct", "deferred"] {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "changed-definition");
        let entry = fake.entry(json!({ "tools": ["echo", "change"], "changed_tools": ["echo", "change"],
            "change_definition": true }));
        let h = env
            .host()
            .config(servers(json!({ "fake": with(entry, json!({ "tier": tier })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        if tier == "deferred" {
            exec(&h, r#"T:execute(nil, { id = "search", name = "tool_search", arguments = { query = "select:echo,change" } }, {})"#).await;
        }
        wait_until(15, "the initial read-only tool", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:readonly(nil, 'mcp__fake__echo')").await }
        })
        .await;
        exec(&h, r#"T:execute(nil, { id = "c1", name = "mcp__fake__change", arguments = {} }, {})"#).await;
        wait_until(10, "the updated schema and safety classification", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"local t = T:get(nil, "mcp__fake__echo")
                       return t ~= nil and t.side_effect == "external" and t.parameters.required ~= nil
                         and t.parameters.required[1] == "text""#,
                )
                .await
            }
        })
        .await;
        h.shutdown().await;
      }
    })
    .await
}

#[tokio::test]
async fn mcp_refresh_detects_empty_array_versus_empty_object_in_schema() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "empty-default");
        let entry = fake.entry(json!({ "tools": ["echo", "change"], "changed_tools": ["echo", "change"],
            "change_empty_default": true }));
        let h = env
            .host()
            .config(servers(json!({ "fake": with(entry, json!({ "tier": "direct" })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        wait_until(15, "the initial tool", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__echo') ~= nil").await }
        })
        .await;
        let before: String = eval(&h, r#"return mare.json.encode(T:get(nil, "mcp__fake__echo").parameters.properties.text.default)"#).await;
        assert_eq!(before, "{}");
        exec(&h, r#"T:execute(nil, { id = "c1", name = "mcp__fake__change", arguments = {} }, {})"#).await;
        wait_until(10, "the updated default", || {
            let h = h.clone();
            async move {
                eval::<bool>(&h, r#"return mare.json.encode(T:get(nil, "mcp__fake__echo").parameters.properties.text.default) == "[]""#).await
            }
        })
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mcp_refresh_with_unchanged_definitions_keeps_tool_generation() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "unchanged-definition");
        let entry = fake.entry(json!({ "tools": ["echo", "change"], "changed_tools": ["echo", "change"] }));
        let h = env
            .host()
            .config(servers(json!({ "fake": with(entry, json!({ "tier": "direct" })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        wait_until(15, "the initial tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__change') ~= nil").await }
        })
        .await;
        exec(
            &h,
            r#"BEFORE = T:generation(nil) CHANGED = false
               C:on("mcp/changed", function() CHANGED = true end)
               T:execute(nil, { id = "c1", name = "mcp__fake__change", arguments = {} }, {})"#,
        )
        .await;
        wait_until(10, "the refresh", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return CHANGED").await }
        })
        .await;
        let unchanged: bool = eval(&h, "return BEFORE == T:generation(nil)").await;
        assert!(unchanged, "an identical tool list must not invalidate cached definitions");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mcp_tool_refresh_waits_for_the_current_turn_to_finish() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "turn-boundary");
        let entry = fake.entry(json!({ "tools": ["echo", "change", "gone"],
            "changed_tools": ["echo", "change", "added"], "change_definition": true }));
        let h = env
            .host()
            .config(servers(json!({ "fake": with(entry, json!({ "tier": "direct" })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        wait_until(15, "the initial tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__gone') ~= nil").await }
        })
        .await;
        exec(
            &h,
            r#"CHANGED = false
               C:on("mcp/changed", function() CHANGED = true end)
               C:emit("agent/turn-start", {})
               T:execute(nil, { id = "change", name = "mcp__fake__change", arguments = {} }, {})"#,
        )
        .await;
        wait_until(10, "the server refresh", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return CHANGED").await }
        })
        .await;
        let stable: bool = eval(
            &h,
            "return T:get(nil, 'mcp__fake__gone') ~= nil and T:get(nil, 'mcp__fake__added') == nil and T:readonly(nil, 'mcp__fake__echo')",
        )
        .await;
        assert!(stable, "the in-flight turn still sees its original tool definitions");
        let updated: bool = eval(
            &h,
            r#"C:emit("agent/turn-end", {})
               return T:get(nil, "mcp__fake__gone") == nil and T:get(nil, "mcp__fake__added") ~= nil
                 and not T:readonly(nil, "mcp__fake__echo")"#,
        )
        .await;
        assert!(updated, "the refresh is applied at the turn boundary");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mcp_refresh_during_request_build_waits_for_the_real_turn_boundary() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "request-build");
        let entry = fake.entry(json!({ "tools": ["echo", "change", "gone"],
            "changed_tools": ["echo", "change", "added"], "change_definition": true }));
        let h = env
            .host()
            .faux(json!([{ "text": "done" }]))
            .config(servers(json!({ "fake": with(entry, json!({ "tier": "direct" })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        wait_until(15, "the initial tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__gone') ~= nil").await }
        })
        .await;
        exec(
            &h,
            r#"CHANGED = false
               C:on("mcp/changed", function() CHANGED = true end)
               C:on("request/build", function()
                 T:execute(nil, { id = "change", name = "mcp__fake__change", arguments = {} }, {})
                 local deadline = mare.task.clock() + 5000
                 while not CHANGED and mare.task.clock() < deadline do mare.task.sleep(20) end
                 BUILD_STABLE = CHANGED and T:get(nil, "mcp__fake__gone") ~= nil
                   and T:get(nil, "mcp__fake__added") == nil and T:readonly(nil, "mcp__fake__echo")
               end)"#,
        )
        .await;
        let result = h.prompt("test", json!({})).await.unwrap();
        assert_eq!(result["text"], "done");
        let (stable, updated): (bool, bool) = eval(
            &h,
            r#"return BUILD_STABLE, T:get(nil, "mcp__fake__gone") == nil
                 and T:get(nil, "mcp__fake__added") ~= nil and not T:readonly(nil, "mcp__fake__echo")"#,
        )
        .await;
        assert!(stable, "the request-build hook must see the original definitions");
        assert!(updated, "the refresh must be applied after the turn");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mcp_late_startup_waits_until_interrupted_turn_ends() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "late-startup");
        let entry = fake.entry(json!({ "tools": ["echo"], "list_delay": 1 }));
        let h = env
            .host()
            .config(servers(json!({ "fake": with(entry, json!({ "tier": "direct" })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"READY, CHANGED = false, false
               C:on("mcp/ready", function() READY = true end)
               C:on("mcp/changed", function(ev) CHANGED = T:get(nil, 'mcp__fake__echo') ~= nil and ev.server end)
               C:emit("agent/turn-start", {})"#,
        )
        .await;
        wait_until(10, "the delayed server", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return READY").await }
        })
        .await;
        let before: bool = eval(&h, "return T:get(nil, 'mcp__fake__echo') == nil").await;
        assert!(before, "the late connection must not add tools during a request");
        let after: bool = eval(&h, r#"C:emit("agent/end", {}) return T:get(nil, 'mcp__fake__echo') ~= nil"#).await;
        assert!(after, "an interrupted request applies pending tools at agent/end");
        // mcp/ready came with no tools (deferred): mcp/changed tells listeners once they exist
        let changed: String = eval(&h, "return tostring(CHANGED)").await;
        assert_eq!(changed, "fake", "mcp/changed after the deferred tools were registered");
        h.shutdown().await;
    })
    .await
}

/// stdio servers get the scrubbed environment with env_include / env_exclude applied, `env`
/// numbers and booleans converted, and `${VAR}` / `${env:VAR}` / `${VAR:-default}` expanded;
/// a missing variable is listed. A table value is an error, not silently dropped.
#[tokio::test]
async fn mcp_environment_policy_expansion_and_values() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MCPT_KEEP", "k");
        env.set_var("MCPT_DROP", "d");
        env.set_var("MCPT_API_KEY", "secret");
        env.set_var("MCPT_VAL", "v1");
        let fake = Fake::new(&env, "env");
        let dump = env.home.path().join("env.json");
        let dotenv = env.home.path().join("vars.env");
        std::fs::write(&dotenv, "export FROM_FILE=\"file value\"\nOVERRIDDEN=file # comment\n").unwrap();
        let entry = with(
            fake.entry(json!({ "env_dump": dump })),
            json!({
                "tier": "direct",
                "env_exclude": ["MCPT_DROP"],
                "env_include": ["MCPT_API_KEY"],
                "env_file": dotenv,
                "env": { "NUM": 42, "FLAG": true, "A": "${MCPT_VAL}", "B": "${env:MCPT_VAL}", "C": "${MCPT_NOPE:-dflt}",
                         "D": "${MCPT_MISSING}", "OVERRIDDEN": "env" },
            }),
        );
        let h = env.host().config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        wait_until(15, "the env dump", || {
            let d = dump.clone();
            async move { std::fs::read_to_string(&d).is_ok_and(|s| s.ends_with('}')) }
        })
        .await;
        let got: Value = serde_json::from_str(&std::fs::read_to_string(&dump).unwrap()).unwrap();
        assert_eq!(got["MCPT_KEEP"], "k");
        assert!(got.get("MCPT_DROP").is_none(), "env_exclude");
        assert_eq!(got["MCPT_API_KEY"], "secret", "env_include keeps a credential-shaped name");
        assert_eq!((got["NUM"].as_str(), got["FLAG"].as_str()), (Some("42"), Some("true")));
        assert_eq!((got["A"].as_str(), got["B"].as_str(), got["C"].as_str()), (Some("v1"), Some("v1"), Some("dflt")));
        assert_eq!((got["FROM_FILE"].as_str(), got["OVERRIDDEN"].as_str()), (Some("file value"), Some("env")));
        let out: String = eval(
            &h,
            r#"local req = { action = "list", lines = {}, code = 0 }
               C:emit("mcp/cli", req) return table.concat(req.lines, "\n")"#,
        )
        .await;
        assert!(out.contains("missing variables: MCPT_MISSING"), "{out}");
        // a table is a configuration error
        global(
            &h,
            "SPEC",
            mare_shared::lua::json_to_lua(
                h.lua(),
                &with(fake.entry(json!({})), json!({ "env": { "BAD": { "x": 1 } } })),
            )
            .unwrap(),
        );
        let err: String = eval(&h, "local ok, e = pcall(mare.mcp.connect, SPEC); return tostring(e)").await;
        assert!(err.contains("env.BAD"), "{err}");
        h.shutdown().await;
    })
    .await
}

/// stderr lines land in the client's tail and in `<state>/mcp.log`; a timed-out call sends
/// `notifications/cancelled`, and so does a call abandoned by its task.
#[tokio::test]
async fn mcp_stderr_is_captured_and_cancellation_is_sent() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "cancel");
        let spec = with(
            fake.entry(json!({ "tools": ["echo", "slow"], "stderr": ["booting fake", "token=abc123secretvalue"] })),
            json!({ "name": "fake" }),
        );
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "SPEC", mare_shared::lua::json_to_lua(h.lua(), &spec).unwrap());
        exec(&h, "CL = mare.mcp.connect(SPEC)").await;
        wait_until(5, "stderr", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #CL:stderr() >= 2").await }
        })
        .await;
        let tail: Vec<String> = eval(&h, "return CL:stderr()").await;
        assert_eq!(tail[0], "booting fake");
        assert!(!tail[1].contains("abc123secretvalue"), "redacted: {tail:?}");
        let log = std::fs::read_to_string(env.home.path().join("state/mcp.log")).unwrap();
        assert!(log.contains("[fake] stderr: booting fake") && !log.contains("abc123secretvalue"), "{log}");

        let err: String =
            eval(&h, "local ok, e = pcall(CL.call, CL, 'slow', {}, { timeout_ms = 300 }); return tostring(e)").await;
        assert!(err.contains("timed out after 300ms"), "{err}");
        wait_until(5, "the cancellation after the timeout", || {
            let f = fake.lines();
            async move { f.iter().filter(|l| l.starts_with("notify notifications/cancelled")).count() == 1 }
        })
        .await;
        // abandoned: the task running the call is aborted
        exec(
            &h,
            r#"local t = C:spawn(function() CL:call('slow', {}, { timeout_ms = 60000 }) end)
               mare.task.sleep(200) t:abort() mare.task.sleep(100)"#,
        )
        .await;
        wait_until(5, "the cancellation of the abandoned call", || {
            let f = fake.lines();
            async move { f.iter().filter(|l| l.starts_with("notify notifications/cancelled")).count() == 2 }
        })
        .await;
        exec(&h, "CL:close()").await;
        h.shutdown().await;
    })
    .await
}

fn project_trusted(b: HostBuilder) -> HostBuilder {
    let mut b = b;
    b.opts.project_trusted = true;
    b
}

/// Project servers (`.mcp.json`) start only once approved; the approval is keyed by name and a
/// hash of the configuration, so changing the command asks again. `--approve-mcps` approves.
#[tokio::test]
async fn mcp_project_servers_need_approval_keyed_by_config_hash() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "approve");
        let write = |extra: Value| {
            let entry = with(fake.entry(json!({})), with(json!({ "tier": "direct" }), extra));
            std::fs::write(env.cwd.join(".mcp.json"), json!({ "mcpServers": { "proj": entry } }).to_string()).unwrap();
        };
        write(json!({}));
        let state = |h: std::sync::Arc<mare_host::Host>| async move {
            eval::<String>(
                &h,
                r#"local req = { action = "list", lines = {}, code = 0 }
                   C:emit("mcp/cli", req) return table.concat(req.lines, "\n")"#,
            )
            .await
        };
        // not approved: not started
        let h = project_trusted(env.host().no_session()).build().await;
        expose(&h);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(state(h.clone()).await.contains("needs_approval"));
        assert_eq!(fake.count("start"), 0);
        h.shutdown().await;
        // --approve-mcps: approved and started; remembered
        let h = project_trusted(env.host().args(json!({ "no_session": true, "approve_mcps": true }))).build().await;
        expose(&h);
        wait_until(15, "the approved server", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__proj__echo') ~= nil").await }
        })
        .await;
        h.shutdown().await;
        let approvals = std::fs::read_to_string(env.home.path().join("state/mcp-approvals.json")).unwrap();
        assert!(approvals.contains("proj|"), "{approvals}");
        let h = project_trusted(env.host().no_session()).build().await;
        expose(&h);
        wait_until(15, "the remembered approval", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__proj__echo') ~= nil").await }
        })
        .await;
        h.shutdown().await;
        // the command changed: asks again
        write(json!({ "env": { "EXTRA": "1" } }));
        let starts = fake.count("start");
        let h = project_trusted(env.host().no_session()).build().await;
        expose(&h);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(state(h.clone()).await.contains("needs_approval"));
        assert_eq!(fake.count("start"), starts);
        h.shutdown().await;
    })
    .await
}

/// `disable` / `enable` are kept per project in `<state>/mcp-disabled.json`; the config file is
/// never rewritten. The user-level `mcp.json` is a configuration source.
#[tokio::test]
async fn mcp_disabled_state_lives_in_the_state_dir_not_the_config() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "disable");
        let cfg_path = env.config_dir().join("mcp.json");
        std::fs::create_dir_all(env.config_dir()).unwrap();
        let text =
            json!({ "mcpServers": { "usr": with(fake.entry(json!({})), json!({ "tier": "direct" })) } }).to_string();
        std::fs::write(&cfg_path, &text).unwrap();
        let cli = |action: &'static str| {
            format!(
                r#"local req = {{ action = "{action}", server = "usr", lines = {{}}, code = 0 }}
                   C:emit("mcp/cli", req) return table.concat(req.lines, "\n")"#
            )
        };
        let h = env.host().no_session().build().await;
        expose(&h);
        wait_until(15, "the user server", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__usr__echo') ~= nil").await }
        })
        .await;
        let _: String = eval(&h, &cli("disable")).await;
        assert!(eval::<bool>(&h, "return T:get(nil, 'mcp__usr__echo') == nil").await, "tools withdrawn");
        h.shutdown().await;
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), text, "config untouched");
        let state = std::fs::read_to_string(env.home.path().join("state/mcp-disabled.json")).unwrap();
        assert!(state.contains("usr"), "{state}");
        let starts = fake.count("start");
        let h = env.host().no_session().build().await;
        expose(&h);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(fake.count("start"), starts, "stays disabled");
        let _: String = eval(&h, &cli("enable")).await;
        wait_until(15, "the re-enabled server", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__usr__echo') ~= nil").await }
        })
        .await;
        h.shutdown().await;
    })
    .await
}

/// `mare mcp list` (the binary): connects to the user's servers and prints their state.
#[test]
fn mcp_cli_list_prints_servers() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = home.path().join("srv.py");
    std::fs::write(&script, SERVER).unwrap();
    let log = home.path().join("srv.log");
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    let entry = json!({ "command": "python3", "args": [script.to_string_lossy(), json!({ "log": log }).to_string()] });
    std::fs::write(home.path().join("config/mcp.json"), json!({ "mcpServers": { "cli": entry } }).to_string()).unwrap();
    let out = std::process::Command::new(mare_bin())
        .args(["mcp", "list"])
        .current_dir(work.path())
        .env("MARE_HOME", home.path())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("cli") && text.contains("connected") && text.contains("1 tools"), "{text}");
}

/// Resources through the three resource tools, a prompt as `/mcp__<server>__<prompt>`, the
/// server's instructions as its system-prompt line, and result shaping: a long text is cut in
/// the middle with the full text saved to a file, a resource link shows name and address, audio
/// gets a note, structured content is passed along with the text.
#[tokio::test]
async fn mcp_resources_prompts_instructions_and_result_shaping() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "rich");
        let entry = with(
            fake.entry(json!({ "rich": true, "tools": ["echo", "big"], "instructions": "Docs search.\nMore detail." })),
            json!({ "tier": "direct" }),
        );
        let h = env.host().config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        wait_until(15, "the tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__big') ~= nil").await }
        })
        .await;
        let (list, read): (String, String) = eval(
            &h,
            r#"local l = T:execute(nil, { id = "r1", name = "list_mcp_resources", arguments = {} }, {})
               local r = T:execute(nil, { id = "r2", name = "read_mcp_resource", arguments = { server = "fake", uri = "mem://a" } }, {})
               local function text(x) return type(x.content) == "table" and x.content[1].text or tostring(x.content) end
               return text(l), text(r)"#,
        )
        .await;
        assert!(list.contains("mem://a") && list.contains("\"server\":\"fake\""), "{list}");
        assert_eq!(read, "body of mem://a");
        let texts: Vec<String> = eval(
            &h,
            r#"local r = T:execute(nil, { id = "b1", name = "mcp__fake__big", arguments = {} }, {})
               local out = {} for _, c in ipairs(r.content) do out[#out + 1] = c.text or c.type end return out"#,
        )
        .await;
        assert!(texts[0].len() < 25_000 && texts[0].contains("chars truncated") && !texts[0].contains("MIDDLE"), "cut");
        let path = texts[0].split("the full result is in ").nth(1).unwrap().split('…').next().unwrap();
        assert!(std::fs::read_to_string(path).unwrap().contains("MIDDLE"), "full text saved");
        assert!(texts[1].contains("mem://a") && texts[1].contains("read_mcp_resource"), "{}", texts[1]);
        assert!(texts[2].contains("audio") && !texts[2].contains("AAAA"), "{}", texts[2]);
        assert!(texts[3].contains("{\"n\":1}"), "{}", texts[3]);
        let system: String = eval(&h, "return C:service('context'):system_prompt(nil)").await;
        assert!(system.contains("- fake: Docs search. (tools listed below)"), "{system}");
        let submitted: String = eval(
            &h,
            r#"local got
               C:on("input/submit", function(ev) got = ev.text end)
               C:service("commands"):run(nil, "/mcp__fake__greet world")
               return got"#,
        )
        .await;
        assert_eq!(submitted, "Hello world");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mcp_large_result_spill_failure_is_a_tool_error() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "spill-failure");
        let entry = with(fake.entry(json!({ "rich": true, "tools": ["big"] })), json!({ "tier": "direct" }));
        let h = env.host().config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        wait_until(15, "the tool", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__big') ~= nil").await }
        })
        .await;
        let (is_error, output): (bool, String) = eval(
            &h,
            r#"mare.mcp.spill = function() error("disk full") end
               local r = T:execute(nil, { id = "b1", name = "mcp__fake__big", arguments = {} }, {})
               return r.is_error == true, mare.json.encode(r.content)"#,
        )
        .await;
        assert!(is_error && output.contains("could not be saved") && output.contains("disk full"), "{output}");
        assert!(!output.contains("chars truncated"), "a partial result must not appear successful: {output}");
        h.shutdown().await;
    })
    .await
}

/// A deferred server's tools overridden to `direct` are declared once the background connect
/// finishes (no send-time wait, SPEC §3.2.1; no cached list here), the rest stay deferred.
#[tokio::test]
async fn mcp_direct_tools_of_a_deferred_server_are_declared_at_startup() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "mixed");
        let entry = with(fake.entry(json!({ "tools": ["echo", "other"] })), json!({ "tools": { "echo": "direct" } }));
        let h = env.host().config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        let (echo, other): (bool, bool) = eval(
            &h,
            r#"C:emit("request/prepare", {})
               local deadline = mare.task.clock() + 10000
               while not T:get(nil, 'mcp__fake__echo') and mare.task.clock() < deadline do mare.task.sleep(25) end
               return T:get(nil, 'mcp__fake__echo') ~= nil, T:get(nil, 'mcp__fake__other') ~= nil"#,
        )
        .await;
        assert!(echo && !other, "echo declared, other deferred");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn required_server_failure_blocks_every_request_before_provider() {
    local(async {
        let env = TestEnv::new().await;
        let missing = env.cwd.join("missing-required-mcp-executable");
        let cfg = json!({ "plugins": { "mcp": { "servers": { "required_test": {
            "command": missing.to_string_lossy(), "tier": "direct", "required": true
        } } } } });
        let h = env.host().faux(json!([{ "text": "provider must not run" }])).config(cfg).no_session().build().await;
        expose(&h);
        exec(&h, "REQUEST_BUILDS = 0; C:on('request/build', function(req) REQUEST_BUILDS = REQUEST_BUILDS + 1; return req end)").await;
        for text in ["first", "second"] {
            let result = h.prompt(text, json!({})).await.unwrap();
            let error = result["error"].as_str().unwrap_or("");
            assert!(error.contains("required MCP server required_test"), "{result}");
        }
        assert_eq!(eval::<i64>(&h, "return REQUEST_BUILDS").await, 0, "provider request was built despite required MCP failure");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn required_mcp_waits_until_tool_registration_finishes() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), r#"
            mare.setup { model = 'faux/echo' }
            mare.mcp.connect = function()
              return {
                info = function() return {} end,
                status = function() return mare._test_mcp_status or 'connected' end,
                resources = function() return {} end,
                resource_templates = function() return {} end,
                tools = function() mare.task.sleep(300); return { { name = 'ready_tool', inputSchema = { type = 'object' } } } end,
                prompts = function() return {} end,
                close = function() end,
                next_event = function() mare.task.sleep(5000); return nil end,
              }
            end
            mare.plugin('mcp', { servers = { delayed = { command = 'fake', tier = 'direct', required = true } } })
        "#).unwrap();
        let h = env.host().user_config(false).faux(json!([{ "text": "ok" }, { "text": "ok again" }])).no_session().build().await;
        expose(&h);
        exec(&h, "DECLARED = false; C:on('request/build', function(req) for _, t in ipairs(req.tools) do if t.name == 'mcp__delayed__ready_tool' then DECLARED = true end end; return req end)").await;
        let result = h.prompt("hello", json!({})).await.unwrap();
        assert_eq!(result["text"], "ok", "{result}");
        assert!(eval::<bool>(&h, "return DECLARED").await, "required tool was absent from the first request");
        exec(&h, "mare._test_mcp_status = 'disconnected'").await;
        let failed = h.prompt("must wait", json!({})).await.unwrap();
        assert!(failed["error"].as_str().unwrap_or("").contains("required MCP server delayed"), "{failed}");
        exec(&h, "mare._test_mcp_status = 'connected'").await;
        let retried = h.prompt("after recovery", json!({})).await.unwrap();
        assert_eq!(retried["text"], "ok again", "{retried}");
        h.shutdown().await;
    }).await
}

/// SPEC §3.2.1: a slow non-required `direct` server does not delay the first request; its tools are
/// absent from that request and declared in the next prompt's.
#[tokio::test]
async fn slow_direct_mcp_does_not_delay_first_request_and_joins_later() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), r#"
            mare.setup { model = 'faux/echo' }
            mare.mcp.connect = function()
              return {
                info = function() return {} end,
                status = function() return 'connected' end,
                resources = function() return {} end,
                resource_templates = function() return {} end,
                tools = function() while not RELEASE do mare.task.sleep(20) end; return { { name = 'late_tool', inputSchema = { type = 'object' } } } end,
                prompts = function() return {} end,
                close = function() end,
                next_event = function() mare.task.sleep(5000); return nil end,
              }
            end
            mare.plugin('mcp', { servers = { slow = { command = 'fake', tier = 'direct' } } })
        "#).unwrap();
        let h = env.host().user_config(false).faux(json!([{ "text": "one" }, { "text": "two" }])).no_session().build().await;
        expose(&h);
        exec(&h, "SEEN = {}; C:on('request/build', function(req) local f = false; for _, t in ipairs(req.tools) do if t.name == 'mcp__slow__late_tool' then f = true end end; SEEN[#SEEN + 1] = f; return req end)").await;
        // the server never finishes connecting until released: the first prompt completing at all
        // proves it did not wait (the timeout is only a hang guard, not a timing assertion)
        let first = tokio::time::timeout(std::time::Duration::from_secs(60), h.prompt("hello", json!({})))
            .await
            .expect("the first request waited for the connecting server")
            .unwrap();
        assert_eq!(first["text"], "one", "{first}");
        assert_eq!(eval::<String>(&h, "return C:service('mcp'):status().servers[1].state").await, "connecting");
        exec(&h, "RELEASE = true").await;
        wait_until(30, "slow MCP to connect", || { let h = h.clone(); async move { eval::<bool>(&h, "return C:service('mcp'):status().servers[1].state == 'connected'").await } }).await;
        let second = h.prompt("again", json!({})).await.unwrap();
        assert_eq!(second["text"], "two", "{second}");
        let seen: Vec<bool> = eval(&h, "return SEEN").await;
        assert_eq!(seen, vec![false, true], "tools join from the next turn");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn readiness_listener_error_fails_closed_before_provider() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "must not run" }])).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"REQUEST_BUILDS = 0
            C:on('request/ready', function() error('readiness sentinel') end)
            C:on('request/build', function(req) REQUEST_BUILDS = REQUEST_BUILDS + 1; return req end)"#,
        )
        .await;
        let result = h.prompt("hello", json!({})).await.unwrap();
        assert!(result["error"].as_str().unwrap_or("").contains("readiness sentinel"), "{result}");
        assert_eq!(eval::<i64>(&h, "return REQUEST_BUILDS").await, 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cancelling_while_required_mcp_connects_stops_before_provider() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), r#"
            mare.setup { model = 'faux/echo' }
            mare.mcp.connect = function()
              mare._mcp_waiting = true
              mare.task.sleep(5000)
              error('connection did not complete')
            end
            mare.plugin('mcp', { servers = { slow = { command = 'fake', tier = 'direct', required = true } } })
        "#).unwrap();
        let h = env.host().user_config(false).faux(json!([{ "text": "must not run" }])).no_session().build().await;
        expose(&h);
        exec(&h, "REQUEST_BUILDS = 0; C:on('request/build', function(req) REQUEST_BUILDS = REQUEST_BUILDS + 1; return req end)").await;
        let worker = h.clone();
        let prompt = tokio::task::spawn_local(async move { worker.prompt("cancel me", json!({})).await });
        wait_until(3, "required MCP to start", || { let h = h.clone(); async move { eval::<bool>(&h, "return mare._mcp_waiting == true and A:busy(nil)").await } }).await;
        h.abort().await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), prompt).await.expect("cancellation did not stop readiness wait").unwrap().unwrap();
        assert!(result["error"].is_string(), "{result}");
        assert_eq!(eval::<i64>(&h, "return REQUEST_BUILDS").await, 0);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn request_preparation_failure_blocks_provider_request() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "must not run" }])).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"REQUEST_BUILDS = 0
            C:on('request/prepare', function() error('preparation sentinel') end)
            C:on('request/build', function(req) REQUEST_BUILDS = REQUEST_BUILDS + 1; return req end)"#,
        )
        .await;
        let result = h.prompt("hello", json!({})).await.unwrap();
        assert!(result["error"].as_str().unwrap_or("").contains("preparation sentinel"), "{result}");
        assert_eq!(eval::<i64>(&h, "return REQUEST_BUILDS").await, 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn required_mcp_request_waits_for_interactive_approval() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "startup-approval");
        let entry = with(fake.entry(json!({})), json!({ "tier": "direct", "required": true }));
        std::fs::write(env.cwd.join(".mcp.json"), json!({ "mcpServers": { "project": entry } }).to_string()).unwrap();
        let mut opts = env.host().faux(json!([{ "text": "approved" }])).no_session().opts;
        opts.mode = mare_shared::ui::Mode::Tui;
        opts.project_trusted = true;
        let ui = mare_shared::ui::UiShared::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *ui.tx.write().unwrap() = Some(tx);
        let h = mare_host::Host::with_ui(opts, ui).await.unwrap();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(mare_shared::ui::UiCmd::Select { title, reply, .. }) = rx.recv().await
                    && title.contains("Start the MCP server project")
                {
                    break reply;
                }
            }
        })
        .await
        .unwrap();
        let host = h.clone();
        let prompt = tokio::task::spawn_local(async move { host.prompt("hello", json!({})).await });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(!prompt.is_finished(), "required server was refused before its approval decision");
        reply.send(Some(mare_shared::ui::SelectReply { index: 0, tab: 0, key: None, filter: String::new() })).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), prompt).await.unwrap().unwrap().unwrap();
        assert_eq!(result["text"], "approved", "{result}");
        assert_eq!(fake.count("start"), 1);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn declined_required_mcp_approval_blocks_request_without_hanging() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "startup-decline");
        let entry = with(fake.entry(json!({})), json!({ "tier": "direct", "required": true }));
        std::fs::write(env.cwd.join(".mcp.json"), json!({ "mcpServers": { "project": entry } }).to_string()).unwrap();
        let mut opts = env.host().faux(json!([{ "text": "must not run" }])).no_session().opts;
        opts.mode = mare_shared::ui::Mode::Tui;
        opts.project_trusted = true;
        let ui = mare_shared::ui::UiShared::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *ui.tx.write().unwrap() = Some(tx);
        let h = mare_host::Host::with_ui(opts, ui).await.unwrap();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(mare_shared::ui::UiCmd::Select { title, reply, .. }) = rx.recv().await
                    && title.contains("Start the MCP server project")
                {
                    break reply;
                }
            }
        })
        .await
        .unwrap();
        let host = h.clone();
        let prompt = tokio::task::spawn_local(async move { host.prompt("hello", json!({})).await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!prompt.is_finished());
        reply.send(Some(mare_shared::ui::SelectReply { index: 1, tab: 0, key: None, filter: String::new() })).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), prompt).await.unwrap().unwrap().unwrap();
        assert!(result["error"].as_str().unwrap_or("").contains("required MCP server project"), "{result}");
        assert_eq!(fake.count("start"), 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn request_preparation_listener_timeout_blocks_provider() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "must not run" }])).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"REQUEST_BUILDS = 0
            C:on('request/prepare', function() mare.task.sleep(5000) end, { timeout_ms = 50 })
            C:on('request/build', function(req) REQUEST_BUILDS = REQUEST_BUILDS + 1; return req end)"#,
        )
        .await;
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), h.prompt("hello", json!({})))
            .await
            .unwrap()
            .unwrap();
        assert!(result["error"].as_str().unwrap_or("").contains("timed out"), "{result}");
        assert_eq!(eval::<i64>(&h, "return REQUEST_BUILDS").await, 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn required_mcp_metadata_failure_never_marks_server_ready() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), r#"
            mare.setup { model = 'faux/echo' }
            mare.mcp.connect = function()
              return {
                info = function() return {} end,
                status = function() return 'connected' end,
                resources = function() return {} end,
                resource_templates = function() return {} end,
                tools = function() error('metadata sentinel') end,
                prompts = function() return {} end,
                close = function() mare._mcp_closed = true end,
              }
            end
            mare.plugin('mcp', { servers = { broken = { command = 'fake', tier = 'direct', required = true } } })
        "#).unwrap();
        let h = env.host().user_config(false).faux(json!([{ "text": "must not run" }])).no_session().build().await;
        expose(&h);
        exec(&h, "REQUEST_BUILDS = 0; C:on('request/build', function(req) REQUEST_BUILDS = REQUEST_BUILDS + 1; return req end)").await;
        for _ in 0..2 {
            let result = h.prompt("hello", json!({})).await.unwrap();
            let error = result["error"].as_str().unwrap_or("");
            assert!(error.contains("required MCP server broken") && error.contains("metadata sentinel"), "{result}");
        }
        assert!(eval::<bool>(&h, "return mare._mcp_closed == true").await);
        assert_eq!(eval::<i64>(&h, "return REQUEST_BUILDS").await, 0);
        h.shutdown().await;
    }).await
}
