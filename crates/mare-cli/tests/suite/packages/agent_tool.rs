//! The `plugins` tool: the agent lists the catalog and enables an entry once the user says yes;
//! the reload that loads it runs after the turn and is reported to the model once.

use std::sync::Arc;

use mare_host::Host;
use mare_shared::ui::Mode;
use serde_json::Value;

use super::*;

/// Give the catalog's `docs` entry a tool, so a request shows whether the plugin is loaded.
fn docs_with_tool(repo: &Path) {
    std::fs::write(
        repo.join("plugins/docs/init.lua"),
        r#"return { name = "docs", inject = { "tools" }, apply = function(ctx)
  ctx.tools:register("docs_lookup", { description = "Look up docs", parameters = { type = "object" },
    execute = function() return { content = "found" } end })
end }
"#,
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "docs tool"]);
}

async fn host(env: &TestEnv, script: Value) -> Arc<Host> {
    let h = env.host().user_config(false).builtins(&["plugins"]).faux(script).build_unchecked_exposed().await;
    exec(
        &h,
        r#"SELECTS, NOTICES, RELOADS = {}, {}, 0
           ANSWER = function() return 1 end
           mare.ui.select = function(o) SELECTS[#SELECTS + 1] = o; return ANSWER(o) end
           C.cordis:on("reload/completed", function() RELOADS = RELOADS + 1 end)"#,
    )
    .await;
    h
}

/// Run the tool and return its structured result.
async fn call(h: &Host, arguments: Value) -> Value {
    global(h, "ARGUMENTS", arguments.to_string());
    let result: String = eval(
        h,
        r#"local r = T:get("plugins").execute(mare.json.decode(ARGUMENTS), { cancel = mare.task.token() })
           return mare.json.encode(r.details)"#,
    )
    .await;
    serde_json::from_str(&result).unwrap()
}

async fn selects(h: &Host) -> usize {
    eval(h, "return #SELECTS").await
}

fn selection(env: &TestEnv) -> Option<Value> {
    let bytes = std::fs::read(env.config_dir().join("plugins.json")).ok()?;
    Some(serde_json::from_slice::<Value>(&bytes).unwrap()["plugins"].clone())
}

fn docs_selected() -> Value {
    json!([{ "source": mare_plugin_manager::DEFAULT_SOURCE, "name": "docs" }])
}

async fn wait_loaded(h: &Arc<Host>) {
    wait_until(WAIT_SECS, "docs to load and the reload to end", || {
        let h = h.clone();
        async move { eval::<bool>(&h, "return RELOADS > 0 and mare.plugins.status('docs').active").await }
    })
    .await;
}

/// Prompt once and return the messages and tool names of the first request.
async fn next_request(h: &Host) -> (String, Vec<String>) {
    // a full reload replaced the services
    expose(h);
    exec(
        h,
        r#"REQUEST = nil
           C.cordis:on("request/build", function(req, next)
             if not REQUEST then
               local names = {}
               for _, t in ipairs(req.tools or {}) do names[#names + 1] = t.name end
               REQUEST = { messages = mare.json.encode(req.messages), tools = names }
             end
             return next()
           end)"#,
    )
    .await;
    let r = h.prompt("next", json!({})).await.unwrap();
    assert!(r["error"].is_null(), "{r}");
    eval(h, "return REQUEST.messages, REQUEST.tools").await
}

fn enable_turn() -> Value {
    json!([
        { "tool_calls": [{ "name": "plugins",
            "arguments": { "action": "enable", "name": "docs", "reason": "It can\nsearch docs" } }] },
        { "text": "done" }
    ])
}

/// Regression guard for the hand-off: the full reload replaces the `plugins` plugin that asked for
/// it, and the model still gets the result exactly once. The status-notice contract is ported from
/// deepseek-harness packages/extensions/plugin-recommendations/tests/recommendations.spec.ts:191-205.
#[tokio::test]
async fn accepted_plugin_loads_after_the_turn_and_is_reported_once() {
    local(async {
        let mut env = TestEnv::new().await;
        let repo = catalog(&mut env);
        docs_with_tool(repo.path());
        let h = host(&env, enable_turn()).await;
        exec(
            &h,
            r#"ANSWER = function(o)
                 LOADED_WHILE_ASKING = mare.plugins.status("docs").active
                 return 1
               end
               C.cordis:on("reload/completed", function(r)
                 for _, name in ipairs(r.reloaded or {}) do
                   if name == "plugins" then REPLACED = true end
                 end
               end)"#,
        )
        .await;

        let r = h.prompt("can you look up docs?", json!({})).await.unwrap();
        assert!(r["error"].is_null(), "{r}");
        let (title, body): (String, String) =
            eval(&h, "return SELECTS[1].title, table.concat(SELECTS[1].body, '|')").await;
        assert!(title.contains("docs"), "{title}");
        assert!(body.starts_with("It can search docs|") && body.contains("run commands"), "{body}");
        assert_eq!(selection(&env), Some(docs_selected()));

        wait_loaded(&h).await;
        assert!(eval::<bool>(&h, "return REPLACED == true").await, "the reload must replace the plugins plugin");
        let (messages, tools) = next_request(&h).await;
        assert!(tools.iter().any(|t| t == "docs_lookup"), "{tools:?}");
        assert_eq!(messages.matches("[plugins] docs is now enabled and loaded").count(), 1, "{messages}");
        assert_eq!(messages.matches("[plugins]").count(), 1, "{messages}");
        assert_eq!(eval::<i64>(&h, "return RELOADS").await, 1);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn declining_changes_nothing() {
    local(async {
        let mut env = TestEnv::new().await;
        let _repo = catalog(&mut env);
        let h = host(&env, json!([])).await;
        exec(&h, "ANSWER = function() return 2 end").await;
        let r = call(&h, json!({ "action": "enable", "name": "docs" })).await;
        assert_eq!((&r["ok"], &r["declined"]), (&json!(false), &json!(true)), "{r}");
        assert_eq!(selects(&h).await, 1);
        assert_eq!(selection(&env), None);
        h.shutdown().await;
    })
    .await
}

/// Refusals never reach the user or the selection file. Ported cases: an invented id
/// (codex-rs/core/tests/suite/request_plugin_install.rs:1241), an entry that is no longer eligible
/// and one that is already enabled (deepseek-harness
/// packages/extensions/plugin-recommendations/tests/recommendations.spec.ts:191 and :144).
#[tokio::test]
async fn unusable_entries_are_refused_without_asking() {
    local(async {
        let mut env = TestEnv::new().await;
        let _repo = catalog(&mut env);
        let other_os = if cfg!(target_os = "linux") { "macos" } else { "linux" };
        let entry = env.home.path().join("data/packages/.catalogs/github.com/signalridge/mare-plugins/plugins/docs");
        std::fs::write(
            entry.join("mare-plugin.toml"),
            format!("name = \"docs\"\ncategory = \"tools\"\nplatforms = [{other_os:?}]\n"),
        )
        .unwrap();
        mare_plugin_manager::set_extra("alt", true, None, &json!({})).unwrap();
        let before = selection(&env);
        let h = host(&env, json!([])).await;

        let r = call(&h, json!({ "action": "enable", "name": "invented" })).await;
        assert_eq!(r["code"], "unknown_plugin", "{r}");
        let r = call(&h, json!({ "action": "enable", "name": "docs" })).await;
        assert_eq!(r["code"], "unsupported_platform", "{r}");
        let r = call(&h, json!({ "action": "enable", "name": "rust" })).await;
        assert_eq!((&r["code"], &r["with"]), (&json!("conflict"), &json!("alt")), "{r}");
        let r = call(&h, json!({ "action": "enable", "name": "alt" })).await;
        assert_eq!(r, json!({ "ok": true, "already_enabled": true }));

        let r = call(&h, json!({ "action": "list" })).await;
        let names: Vec<_> = r["plugins"].as_array().unwrap().iter().map(|p| p["name"].clone()).collect();
        assert_eq!((names, &r["hidden"]), (vec![json!("alt")], &json!(2)), "{r}");

        assert_eq!(selects(&h).await, 0);
        assert_eq!(selection(&env), before);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn entry_declared_in_init_lua_is_left_to_the_user() {
    local(async {
        let mut env = TestEnv::new().await;
        let _repo = catalog(&mut env);
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.plugins.add { { \"signalridge/mare-plugins\", only = { \"docs\" } } }\n",
        )
        .unwrap();
        let h = host(&env, json!([])).await;
        let r = call(&h, json!({ "action": "enable", "name": "docs" })).await;
        assert_eq!(r["code"], "managed", "{r}");
        assert_eq!((selects(&h).await, selection(&env)), (0, None));
        h.shutdown().await;
    })
    .await
}

/// While a request lease is held (here by the test, in a session by a background subagent), the
/// reload never runs. It is retried by a timer without another turn, or when the next turn ends.
#[tokio::test]
async fn reload_waits_for_a_held_request_and_gives_up_with_one_notice() {
    local(async {
        let mut env = TestEnv::new().await;
        let repo = catalog(&mut env);
        docs_with_tool(repo.path());
        let h = host(&env, json!([{ "text": "ok" }])).await;
        const HOLD: &str = r#"LEASE = assert(C.cordis:get("kernel"):request_lease(mare.task.token()))"#;
        // the attempt runs in a task of its own: let it end before the next one
        const SETTLE: &str = r#"C.cordis.bus:emit("agent/settled", { busy = false }); mare.task.sleep(50)"#;

        exec(&h, HOLD).await;
        let r = call(&h, json!({ "action": "enable", "name": "docs" })).await;
        assert_eq!((&r["ok"], &r["enabled"]), (&json!(true), &json!(true)), "{r}");
        exec(&h, "mare.ui.notify = function(text) NOTICES[#NOTICES + 1] = text end").await;
        for _ in 0..6 {
            exec(&h, SETTLE).await;
        }
        let (reloads, told): (i64, String) = eval(&h, "return RELOADS, table.concat(NOTICES, '|')").await;
        assert_eq!(reloads, 0, "a reload ran while a request held the lease");
        assert_eq!(told.matches("run /reload").count(), 1, "{told}");
        exec(&h, "LEASE:release()").await;
        let (messages, _) = next_request(&h).await;
        assert_eq!(messages.matches("ask the user to run /reload").count(), 1, "{messages}");
        assert_eq!(eval::<i64>(&h, "return RELOADS").await, 0, "the request was given up");

        // a second plugin: one refused try, then only the timer is left to retry it
        exec(&h, HOLD).await;
        let r = call(&h, json!({ "action": "enable", "name": "alt" })).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        exec(&h, SETTLE).await;
        assert_eq!(eval::<i64>(&h, "return RELOADS").await, 0);
        exec(&h, "LEASE:release()").await;
        wait_loaded(&h).await;
        let (messages, _) = next_request(&h).await;
        assert_eq!(messages.matches("[plugins] alt is now enabled and loaded").count(), 1, "{messages}");
        h.shutdown().await;
    })
    .await
}

/// A failed download keeps the user's answer (the next reload or start installs the plugin) and asks
/// for no reload: there is nothing on disk to load.
#[tokio::test]
async fn failed_sync_keeps_the_choice_and_does_not_reload() {
    local(async {
        let mut env = TestEnv::new().await;
        drop(catalog(&mut env)); // the catalog is cached, its repository is gone
        let h = host(&env, json!([])).await;
        let r = call(&h, json!({ "action": "enable", "name": "docs" })).await;
        assert_eq!((&r["ok"], &r["saved"], &r["code"]), (&json!(false), &json!(true), &json!("sync_failed")), "{r}");
        assert!(r["error"].as_str().is_some_and(|e| !e.is_empty() && !e.contains('\n')), "{r}");
        assert_eq!(selection(&env), Some(docs_selected()));
        let queued: bool = eval(&h, "return mare.shared('plugins.pending_reload').entry ~= nil").await;
        assert!(!queued, "nothing can be loaded yet");
        h.shutdown().await;
    })
    .await
}

/// A full reload reopens a saved session but ends an unsaved one, so there the user picks the moment.
#[tokio::test]
async fn unsaved_session_is_not_reloaded_under_the_user() {
    local(async {
        let mut env = TestEnv::new().await;
        let _repo = catalog(&mut env);
        let h = env.host().user_config(false).builtins(&["plugins"]).no_session().build_exposed().await;
        exec(&h, "mare.ui.select = function() return 1 end").await;
        let r = call(&h, json!({ "action": "enable", "name": "docs" })).await;
        assert_eq!((&r["ok"], &r["loads"]), (&json!(true), &json!("on /reload")), "{r}");
        assert_eq!(selection(&env), Some(docs_selected()));
        let queued: bool = eval(&h, "return mare.shared('plugins.pending_reload').entry ~= nil").await;
        assert!(!queued, "the reload would drop the conversation");
        h.shutdown().await;
    })
    .await
}

/// Cancelling the call (Ctrl-C, an interrupted turn) closes the question and stops the download.
#[tokio::test]
async fn cancelling_the_call_stops_the_question_and_the_sync() {
    local(async {
        let mut env = TestEnv::new().await;
        let _repo = catalog(&mut env);
        let h = host(&env, json!([])).await;
        let (question, sync): (bool, bool) = eval(
            &h,
            r#"local question, sync
               ANSWER = function(o) question = o.cancel; return 1 end
               mare.plugins.run = function(_, _, opts) sync = opts.cancel; return { ok = false, error = "cancelled", log = {} } end
               local token = mare.task.token()
               T:get("plugins").execute({ action = "enable", name = "docs" }, { cancel = token })
               token:cancel()
               return question:is_cancelled(), sync:is_cancelled()"#,
        )
        .await;
        assert!(question && sync, "question={question} sync={sync}");
        h.shutdown().await;
    })
    .await
}

/// Nobody can answer in a headless run: ported from codex-rs/core/tests/suite/request_plugin_install.rs:1696
/// (Codex leaves the tool out there; mare refuses the call).
#[tokio::test]
async fn without_a_ui_nothing_is_enabled() {
    local(async {
        let mut env = TestEnv::new().await;
        let _repo = catalog(&mut env);
        let h = env.host().builtins(&["plugins"]).no_session().build_exposed().await;
        let r = call(&h, json!({ "action": "enable", "name": "docs" })).await;
        assert_eq!((&r["ok"], &r["code"]), (&json!(false), &json!("no_ui")), "{r}");
        assert_eq!(selection(&env), None);
        h.shutdown().await;
    })
    .await
}

/// Only the root agent may suggest plugins: ported from
/// codex-rs/core/tests/suite/request_plugin_install.rs:1020.
#[tokio::test]
async fn subagents_do_not_get_the_tool() {
    local(async {
        let env = TestEnv::new().await;
        for (mode, offered) in [(Mode::Print, true), (Mode::Child, false)] {
            let mut b = env.host().builtins(&["plugins"]).no_session();
            b.opts.mode = mode;
            let h = b.build_exposed().await;
            assert_eq!(eval::<bool>(&h, "return T:get('plugins') ~= nil").await, offered, "{mode:?}");
            h.shutdown().await;
        }
    })
    .await
}
