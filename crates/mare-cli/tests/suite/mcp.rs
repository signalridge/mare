//! The builtin `mcp` plugin and the `mare.mcp` primitive against a scripted stdio server (SPEC
//! §5.2.1): listing bounds, tool-name hashing and collisions, reconnect after a crash,
//! list_changed refresh (debounced), the environment policy, stderr capture, cancellation,
//! approvals, the per-project disabled state and variable expansion. Unix only (python3).
#![cfg(unix)]

use crate::common::*;
use serde_json::{Value, json};

mod approval;
mod listing;
mod refresh;
mod required;
mod results;
mod server_process;

/// A stdio MCP server driven by a JSON config (argv[1]); every message it receives is appended
/// to `log` as `<method>` (`notify <method> <requestId>` for notifications), and it writes
/// `start` on each launch. Options: `tools` (names), `pages` (always another cursor),
/// `list_delay` (seconds before answering tools/list), `stderr` (lines printed at start),
/// `env_dump` (file to write its environment to). Tools: `echo`, `crash` (exits), `slow`
/// (answers after 10 min: never, within a test), `change` (switches to `changed_tools` and sends three list_changed),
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
                time.sleep(600)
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
