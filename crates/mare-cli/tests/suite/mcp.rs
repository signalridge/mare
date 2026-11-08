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
lock = threading.Lock()
def send(m):
    with lock:
        sys.stdout.write(json.dumps(m) + "\n")
        sys.stdout.flush()
def tool(n):
    return {"name": n, "description": "tool " + n, "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}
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

/// A deferred server's tools overridden to `direct` are declared for the first request (the
/// server connects in the background when there's no cached list), the rest stay deferred.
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
               return T:get(nil, 'mcp__fake__echo') ~= nil, T:get(nil, 'mcp__fake__other') ~= nil"#,
        )
        .await;
        assert!(echo && !other, "echo declared, other deferred");
        h.shutdown().await;
    })
    .await
}
