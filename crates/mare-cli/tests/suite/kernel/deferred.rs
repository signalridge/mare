//! CK-2 §13: plugins with `startup = "deferred"` start after the host is ready (the TUI after its
//! first frame; `-p` / `--json` in the background after `app/ready`; RPC/ACP at once). The first
//! request is not held up by them, and a lookup of one of their services or commands waits for
//! them instead of failing.

use crate::common::*;
use serde_json::json;
use std::sync::Arc;

fn write_plugin(env: &TestEnv, name: &str, src: &str) {
    let dir = env.home.path().join("config/plugins");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{name}.lua")), src).unwrap();
}

/// A Print-mode host (the `-p` path) reading the user plugins.
async fn host(env: &TestEnv) -> Arc<mare_host::Host> {
    let b = env.host().user_plugins().no_session();
    let h = mare_host::Host::new(b.opts).await.unwrap();
    expose(&h);
    h
}

const SLOW: &str = r#"return { name = "slow", startup = "deferred", apply = function()
  mare._slow_started = true
  mare.task.sleep(5000)
  mare._slow_done = true
end }"#;

const LAZY_SVC: &str = r#"return { name = "lazysvc", startup = "deferred", provide = { "lazysvc" }, apply = function(ctx)
  mare.task.sleep(300)
  ctx:provide("lazysvc", { ping = function() return "pong" end }, { contract = { methods = { ping = { doc = "ping",
    expose = "lua", params = { type = "object", properties = {}, additionalProperties = false }, order = {} } } } })
end }"#;

const LAZY_CMD: &str = r#"return { name = "lazycmd", startup = "deferred", apply = function(ctx)
  mare.task.sleep(300)
  ctx:inject({ "commands" }, function(ctx)
    ctx.commands:register("lazy", { description = "a deferred command", run = function() mare._lazy_ran = true end })
  end)
end }"#;

#[tokio::test]
async fn the_first_request_is_not_held_up_by_a_deferred_plugin() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "slow", SLOW);
        let h = host(&env).await;
        let t = std::time::Instant::now();
        let r = h.prompt("hi", json!({})).await.unwrap();
        let took = t.elapsed();
        let (pending, done): (bool, Option<bool>) = eval(&h, "return mare.plugins.deferred(), mare._slow_done").await;
        let problems = h.kernel.problems();
        h.shutdown().await;
        assert!(r["error"].is_null(), "{r}");
        assert!(took < std::time::Duration::from_secs(4), "the request waited for the deferred plugin: {took:?}");
        assert!(pending, "the deferred plugin finished before the request: {:?}", problems);
        assert_eq!(done, None);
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
