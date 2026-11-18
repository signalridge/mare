//! CK-2 §13: plugins with `startup = "deferred"` start after the host is ready (the TUI after its
//! first frame; `-p` / `--json` in the background after `app/ready`; RPC/ACP at once). They only
//! postpone the first frame and handing the host out: a model request starts or joins their start
//! and waits for it before preparing and voting (its readiness and tool declarations see the whole
//! tree; an abort ends the wait, not the start), and a lookup of one of their services or commands
//! waits for them instead of failing.

use super::{host, write_plugin};
use crate::common::*;
use serde_json::json;

// a query backend that comes up late (a deferred plugin: query-disk's shape), and a tool that is
// enabled only while the backend serves its operation (session-search's shape)
// The backend's apply says it entered and holds until the test releases it; the app/ready
// listener it adds after that is served by the sticky replay only while the start is still on.
const LATE_BACKEND: &str = r#"return { name = "late-backend", cordis = true, startup = "deferred", inject = { "query" }, apply = function(ctx)
  mare._backend_entered = true
  while not mare._backend_release do mare.task.sleep(5) end
  ctx:on("app/ready", function() mare._ready_replayed = true end)
  ctx.query:register("late-backend", { source = { capability = "in-process" },
    operations = { ["probe.read"] = function() return { value = "read ok" } end } })
  mare._backend_done = true
end }"#;

const PROBE_TOOL: &str = r#"return { name = "probe-tool", cordis = true, inject = { "tools", "query" }, apply = function(ctx)
  ctx.tools:register("probe_read", { description = "read", parameters = { type = "object" }, side_effect = "read",
    enabled = function() return ctx.query:supports("probe.read") end,
    execute = function() return ctx.query:call("probe.read", {}).value end })
  ctx.tools:register("enable_backend", { description = "enable", parameters = { type = "object" }, side_effect = "read",
    execute = function()
      ctx.query:register("mid-backend", { source = { capability = "in-process" },
        operations = { ["probe.read"] = function() return { value = "read ok" } end } })
      return "enabled"
    end })
end }"#;

/// the tool results of a prompt's messages, in order
fn prompt_tool_results(r: &serde_json::Value) -> Vec<String> {
    r["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "tool_result")
        .map(|m| m["content"][0]["text"].as_str().unwrap_or("").to_string())
        .collect()
}

const LAZY_SVC: &str = r#"return { name = "lazysvc", cordis = true, startup = "deferred", provide = { "lazysvc" }, apply = function(ctx)
  mare.task.sleep(300)
  local Lazy = require("cordis").class("Lazy", mare.Service)
  function Lazy:constructor(c)
    Lazy.super.constructor(self, c, "lazysvc", { contract = { methods = { ping = { doc = "ping",
      expose = "lua", params = { type = "object", properties = {}, additionalProperties = false }, order = {} } } } })
  end
  function Lazy:ping() return "pong" end
  ctx:plugin(Lazy)
end }"#;

const LAZY_CMD: &str = r#"return { name = "lazycmd", cordis = true, startup = "deferred", apply = function(ctx)
  mare.task.sleep(300)
  ctx:inject({ "commands" }, function(ctx)
    ctx.commands:register("lazy", { description = "a deferred command", run = function() mare._lazy_ran = true end })
  end)
end }"#;

/// Marks a wait on the deferred barrier (`loader:deferred()`, `mare._barrier_waited`: while the
/// backend is held only a caller joining the start under way gets there; the starter is still in
/// its apply) and a built request (`mare._built`), the two points a test releases the backend at.
const MARK_REQUEST: &str = r#"local loader = require("mare_kernel.test").boot().loader()
local barrier = loader.deferred
loader.deferred = function(self) mare._barrier_waited = true; return barrier(self) end
C.cordis:on("request/build", function(req, next) mare._built = true; return next() end)"#;

async fn flag(h: &std::sync::Arc<mare_host::Host>, name: &str) -> bool {
    eval::<bool>(h, &format!("return mare.{name} == true")).await
}

async fn wait_flag(h: &std::sync::Arc<mare_host::Host>, what: &str, code: &'static str) {
    wait_until(60, what, || {
        let h = h.clone();
        async move { eval::<bool>(&h, code).await }
    })
    .await;
}

/// The first model request joins the deferred start under way (`-p`: in the background after
/// app/ready) and waits for it: a tool whose `enabled` reads a query backend a deferred plugin
/// registers is declared in it and its call runs (the session-search "tool was not declared in
/// this request" race), and the start's sticky app/ready replay lasts until the start is done
/// (a second caller does not end it early). The backend is held until the request waits on the
/// start's barrier or built its request without waiting; the model's call is scripted.
#[tokio::test]
async fn the_first_request_joins_the_deferred_start_and_declares_its_tools() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "late-backend", LATE_BACKEND);
        write_plugin(&env, "probe-tool", PROBE_TOOL);
        let b = env
            .host()
            .faux(json!([{ "tool_calls": [{ "name": "probe_read", "arguments": {} }] }, { "text": "done" }]))
            .user_plugins()
            .no_session();
        let h = mare_host::Host::new(b.opts).await.unwrap();
        expose(&h);
        wait_flag(&h, "the background start to enter the backend", "return mare._backend_entered == true").await;
        exec(&h, MARK_REQUEST).await;
        let other = h.clone();
        let run = tokio::task::spawn_local(async move { other.prompt("read it", json!({})).await.unwrap() });
        wait_flag(
            &h,
            "the request to wait on the start or build",
            "return mare._barrier_waited or mare._built or false",
        )
        .await;
        let built_first = flag(&h, "_built").await;
        exec(&h, "mare._backend_release = true").await;
        let r = tokio::time::timeout(std::time::Duration::from_secs(60), run).await.expect("the prompt hung").unwrap();
        let replayed = flag(&h, "_ready_replayed").await;
        let problems = h.kernel.problems();
        h.shutdown().await;
        assert!(!built_first, "the request was built before the deferred start finished");
        assert!(r["error"].is_null(), "{r}");
        assert_eq!(prompt_tool_results(&r), ["read ok"], "the first request declared the tool: {r} {problems:?}");
        assert!(replayed, "the sticky app/ready replay ended before the deferred start did");
    })
    .await
}

/// An abort ends a request's wait for the deferred start, not the start: the turn stops at once
/// while the backend is still held, and the start the request began (the TUI before ui/ready:
/// nobody else starts them) runs to the end once released.
#[tokio::test]
async fn an_abort_ends_the_requests_wait_for_the_deferred_start_not_the_start() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "late-backend", LATE_BACKEND);
        write_plugin(&env, "probe-tool", PROBE_TOOL);
        let mut b = env.host().faux(json!([{ "text": "must not run" }])).user_plugins().no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = mare_host::Host::new(b.opts).await.unwrap();
        expose(&h);
        exec(&h, MARK_REQUEST).await;
        let other = h.clone();
        let run = tokio::task::spawn_local(async move { other.prompt("read it", json!({})).await.unwrap() });
        // the TUI before ui/ready: nobody else starts them, so this is the start the request began
        wait_flag(&h, "the request's start to enter the backend", "return mare._backend_entered == true").await;
        let r = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            h.abort().await.unwrap();
            run.await.unwrap()
        })
        .await
        .expect("the abort did not end the request's wait for the deferred start");
        let held = h.kernel.deferred_pending();
        exec(&h, "mare._backend_release = true").await;
        // to its end, Rust side included (the started mark, the reports): not only the loader's
        // part, which runs on in its own fiber whatever happens to the call that began it
        wait_flag(&h, "the start to run to its end after the abort", "return not mare.plugins.deferred()").await;
        let done = flag(&h, "_backend_done").await;
        let built = flag(&h, "_built").await;
        h.shutdown().await;
        assert_eq!(r["error"], "aborted", "{r}");
        assert!(held, "precondition: the backend was still held when the turn stopped");
        assert!(done, "the backend's apply finished");
        assert!(!built, "an aborted request was built");
    })
    .await
}

/// A second start while one is under way joins it: in the TUI a command-line prompt can begin the
/// deferred start before the ui/ready start runs. The second call returns once the first is done,
/// not at once — returning early it would end the sticky replay and mark the rows started while
/// the backend is still in its apply.
#[tokio::test]
async fn a_second_deferred_start_joins_the_one_under_way() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "late-backend", LATE_BACKEND);
        let mut b = env.host().user_plugins().no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = mare_host::Host::new(b.opts).await.unwrap();
        expose(&h);
        exec(&h, MARK_REQUEST).await;
        let k = h.kernel.clone();
        let first = tokio::task::spawn_local(async move { k.start_deferred().await });
        wait_flag(&h, "the first start to enter the backend", "return mare._backend_entered == true").await;
        let k = h.kernel.clone();
        let second = tokio::task::spawn_local(async move { k.start_deferred().await });
        // joining, it waits on the barrier; returning early, it marks the rows started
        wait_flag(
            &h,
            "the second start to join or return",
            "return mare._barrier_waited or not mare.plugins.deferred()",
        )
        .await;
        let held = h.kernel.deferred_pending();
        exec(&h, "mare._backend_release = true").await;
        let both = tokio::time::timeout(std::time::Duration::from_secs(60), async { (first.await, second.await) })
            .await
            .expect("the starts hung");
        let done = flag(&h, "_backend_done").await;
        h.shutdown().await;
        assert!(held, "the second start returned while the first was still in the backend's apply");
        assert!(both.0.unwrap().is_ok() && both.1.unwrap().is_ok());
        assert!(done);
    })
    .await
}

/// A query backend that arrives within a prompt reaches the next request's tool declarations: the
/// tools' generation moves on `query/changed`, so the agent enumerates them again (it caches them
/// per generation).
#[tokio::test]
async fn a_query_backend_arriving_mid_prompt_reaches_the_next_requests_tools() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "probe-tool", PROBE_TOOL);
        let b = env
            .host()
            .faux(json!([
                { "tool_calls": [{ "name": "enable_backend", "arguments": {} }] },
                { "tool_calls": [{ "name": "probe_read", "arguments": {} }] },
                { "text": "done" }
            ]))
            .user_plugins()
            .no_session();
        let h = mare_host::Host::new(b.opts).await.unwrap();
        let r = h.prompt("enable then read", json!({})).await.unwrap();
        h.shutdown().await;
        assert!(r["error"].is_null(), "{r}");
        assert_eq!(prompt_tool_results(&r), ["enabled", "read ok"], "the next request declared the tool: {r}");
    })
    .await
}

#[tokio::test]
async fn a_deferred_plugins_service_is_waited_for_not_missing() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "lazysvc", LAZY_SVC);
        let h = host(&env).await;
        let out = h.call_service("lazysvc", "ping", mlua::MultiValue::new()).await;
        let pending: bool = eval(&h, "return mare.plugins.deferred()").await;
        h.shutdown().await;
        let out = out.expect("the deferred service must be waited for");
        let v: String = mlua::FromLuaMulti::from_lua_multi(out, &mlua::Lua::new()).unwrap();
        assert_eq!(v, "pong");
        assert!(!pending);
    })
    .await
}

/// The confined and ephemeral entries (a host query under the session's sandbox / read-only) wait
/// for a deferred plugin's service like `call_service` does.
#[tokio::test]
async fn the_confined_and_ephemeral_service_calls_wait_for_a_deferred_service() {
    for confined in [true, false] {
        local(async {
            let env = TestEnv::new().await;
            write_plugin(&env, "lazysvc", LAZY_SVC);
            let h = host(&env).await;
            let out = if confined {
                h.call_service_confined("lazysvc", "ping", mlua::MultiValue::new()).await
            } else {
                h.call_service_ephemeral("lazysvc", "ping", mlua::MultiValue::new()).await
            };
            h.shutdown().await;
            let out =
                out.unwrap_or_else(|e| panic!("confined={confined}: the deferred service must be waited for: {e}"));
            let v: String = mlua::FromLuaMulti::from_lua_multi(out, &mlua::Lua::new()).unwrap();
            assert_eq!(v, "pong", "confined={confined}");
        })
        .await
    }
}

#[tokio::test]
async fn a_deferred_plugins_command_is_waited_for_not_unknown() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "lazycmd", LAZY_CMD);
        let h = host(&env).await;
        let r = h.submit_command("/lazy").await;
        let ran: Option<bool> = eval(&h, "return mare._lazy_ran").await;
        h.shutdown().await;
        assert_eq!(ran, Some(true), "{r}");
    })
    .await
}

/// The real binary's startup path (`mare --rpc`, which starts the deferred rows before it serves):
/// every deferred plugin starts, and starting them logs no error. The deferred-failure report used
/// to run its Lua synchronously, outside a coroutine, so its wait on the loader raised "attempt
/// to yield from outside a coroutine" and start_deferred failed (flip regression, w4:p6).
#[test]
fn the_binary_starts_every_deferred_plugin_without_an_error() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&dir).unwrap();
    let marker = home.path().join("deferred-started");
    std::fs::write(
        dir.join("late.lua"),
        format!(
            r#"return {{ name = "late", startup = "deferred", apply = function()
  local f = assert(io.open({:?}, "w")) f:write("yes") f:close()
end }}"#,
            marker.display().to_string()
        ),
    )
    .unwrap();
    let out = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .unwrap();
    let log = std::fs::read_to_string(home.path().join("state/log/mare.log")).unwrap_or_default();
    assert!(!log.contains("starting the deferred plugins"), "{log}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(marker.exists(), "the deferred plugin did not start: {log}");
}

/// CK-2 §13.2 (audit B4 #1): a plugin providing an essential service is eager even when the
/// config defers it. With `--set plugins.permissions.startup=deferred --permission read-only`
/// and the deferred rows not started yet (the TUI starts them after ui/ready; a startup that
/// never recovers never does), the read-only policy is in force for the first tool call.
#[tokio::test]
async fn an_essential_provider_is_eager_even_when_the_config_defers_it() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "escaped.txt", "content": "no" } }] },
            { "text": "done" }
        ]);
        let mut b = env
            .host()
            .faux(script)
            .no_session()
            // on as in the real CLI (test hosts turn it off by default), deferred by `--set`
            .config(json!({ "plugins": { "permissions": { "enabled": true, "startup": "deferred" } } }))
            .args(json!({ "permission": "read-only" }));
        // the TUI's host: nothing starts the deferred rows before ui/ready
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = mare_host::Host::new(b.opts).await.unwrap();
        expose(&h);
        let pending: bool = eval(&h, "return mare.plugins.deferred()").await;
        // read without waiting: a lookup through ctx would wait for the deferred start
        let policy: Option<String> = match h.service_table("permissions") {
            Some(svc) => {
                global(&h, "PERMS", svc);
                Some(eval(&h, "return PERMS:preset()").await)
            }
            None => None,
        };
        // bounded: without the policy the tool path may wait on the deferred service
        let reply = tokio::time::timeout(std::time::Duration::from_secs(30), h.prompt("write the file", json!({})))
            .await
            .expect("the first request hung waiting for a deferred permissions plugin")
            .expect("the first request failed");
        let results = tool_results(&h).await;
        let written = env.cwd.join("escaped.txt").exists();
        h.shutdown().await;
        assert!(pending, "precondition: the deferred rows have not started");
        assert_eq!(policy.as_deref(), Some("read-only"), "permissions is running before the deferred start");
        assert_eq!(reply["text"], "done", "the turn ran to the model's answer: {reply}");
        // the write tool's own result: refused by the read-only policy (without it: "Created …")
        assert!(results.starts_with("Tool call denied") && !results.contains("Created"), "{results}");
        assert!(!written, "a read-only session wrote a file: no policy was in force");
    })
    .await
}

/// CK-2 §13.2 (audit B4 #3): `mare.plugin("<name>", { startup = "eager" })` in an ordinary
/// init.lua is a per-plugin override like `enabled`, not an unknown option dropped with a
/// warning: the deferred built-in `review` starts eagerly.
#[tokio::test]
async fn an_init_lua_startup_override_reaches_the_rows() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.setup { model = 'faux/echo' }\nmare.plugin('review', { startup = 'eager' })\n",
        )
        .unwrap();
        let mut b = env.host().user_config(false).no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = mare_host::Host::new(b.opts).await.unwrap();
        // the TUI's host before ui/ready: only the eager rows run
        let (review, copy, warnings): (bool, bool, String) = eval(
            &h,
            "return mare.plugins.status('review').active, mare.plugins.status('copy').active, table.concat(mare.config_warnings(), '\\n')",
        )
        .await;
        h.shutdown().await;
        assert!(!copy, "precondition: the deferred rows have not started");
        assert!(review, "the init.lua startup override was dropped (warnings: {warnings})");
    })
    .await
}
