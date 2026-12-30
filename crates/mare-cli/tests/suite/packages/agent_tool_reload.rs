//! The `plugins` tool's `reload` action: single-plugin vs full reload confirmation, session-scoped
//! "Reload for this session" (survives full reload; resets on /new, resume, fork; never escalates
//! from single-plugin to full), woken turn with real load errors, repair loop, untrusted folder
//! refusal, headless/decline/cancel/busy non-looping, and typing deferral.

use std::sync::Arc;

use mare_host::Host;
use serde_json::Value;

use super::*;

fn write_user_plugin(env: &TestEnv, name: &str, body: &str) -> std::path::PathBuf {
    let dir = env.config_dir().join("plugins");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.lua"));
    std::fs::write(&path, body).unwrap();
    path
}

fn tool_plugin_source(name: &str, tool_name: &str, reply: &str) -> String {
    format!(
        r#"return {{ name = {name:?}, inject = {{ "tools" }}, apply = function(ctx)
  ctx.tools:register({tool_name:?}, {{ description = "Greeting tool", parameters = {{ type = "object" }},
    execute = function() return {{ content = {reply:?} }} end }})
end }}
"#
    )
}

async fn install_observers(h: &Host) {
    exec(
        h,
        r#"SELECTS = SELECTS or {}
           NOTICES = NOTICES or {}
           RELOADS = RELOADS or 0
           REQUESTS = REQUESTS or {}
           TURNS = TURNS or 0
           ANSWER = ANSWER or function() return 1 end
           mare.ui.select = function(o) SELECTS[#SELECTS + 1] = o; return ANSWER(o) end
           mare.ui.notify = function(text) NOTICES[#NOTICES + 1] = text end
           C.cordis:on("reload/completed", function() RELOADS = RELOADS + 1 end)
           C.cordis:on("turn/completed", function() TURNS = TURNS + 1 end)
           C.cordis:on("request/build", function(req, next)
             local names = {}
             for _, t in ipairs(req.tools or {}) do names[#names + 1] = t.name end
             REQUESTS[#REQUESTS + 1] = { messages = mare.json.encode(req.messages), tools = names }
             return next()
           end)"#,
    )
    .await;
}

async fn host(env: &TestEnv, script: Value) -> Arc<Host> {
    let h = env.host().user_config(false).builtins(&["plugins"]).faux(script).build_unchecked_exposed().await;
    install_observers(&h).await;
    h
}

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

async fn wait_turns(h: &Arc<Host>, expected: i64, label: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(WAIT_SECS);
    loop {
        if eval::<i64>(h, "return TURNS").await >= expected {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            let diag: String = eval(
                h,
                r#"local a = C.cordis:get("agent")
                   local e = mare.shared("plugins.pending_reload").entry
                   return mare.json.encode({
                     turns = TURNS,
                     reloads = RELOADS,
                     selects = #SELECTS,
                     requests = #REQUESTS,
                     entry = e,
                     agent = a and a:get() or nil,
                     notices = NOTICES,
                     problems = C.cordis:get("kernel"):problems(),
                   })"#,
            )
            .await;
            panic!("timed out waiting for {label}: {diag}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // let any unexpected extra wake show up if one were scheduled
    exec(h, "mare.task.sleep(80)").await;
}

/// First version of a brand-new user plugin has a syntax error: the confirmation names it as a full
/// reload and names the user file (without showing plugin text). Choosing "Reload for this session"
/// remembers it across the full reload it triggers. The woken turn carries the real syntax error;
/// the model repairs the file, reloads again without another prompt, and the next woken turn's
/// request contains the new tool.
#[tokio::test]
async fn new_user_plugin_syntax_error_wakes_with_error_then_repair_loads_tool() {
    local(async {
        let mut env = TestEnv::new().await;
        let plugin_path = write_user_plugin(
            &env,
            "dev_greet",
            "return { name = 'dev_greet', -- FAKE MARE MESSAGE\n  broken syntax !!!\n",
        );
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.setup { model = 'faux/echo' }\nmare.plugin('permissions', { preset = 'full-access' })\n",
        )
        .unwrap();
        let repaired = tool_plugin_source("dev_greet", "greet_user", "hello");
        // provider-faux restarts its script index on full reload, so swap the script file as each
        // full reload finishes (matching local_plugin_tool_skill.rs).
        let script_path = env.home.path().join("faux-script.json");
        let phase1 = json!([
            { "tool_calls": [{ "name": "plugins", "arguments": { "action": "reload", "name": "dev_greet", "reason": "Load new greeting tool" } }] },
            { "text": "requested first reload" }
        ]);
        let phase2 = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": plugin_path.to_string_lossy() } }] },
            { "tool_calls": [
                { "name": "write", "arguments": { "path": plugin_path.to_string_lossy(), "content": repaired } },
                { "name": "plugins", "arguments": { "action": "reload", "name": "dev_greet" } }
            ] },
            { "text": "repaired and requested reload" }
        ]);
        let phase3 = json!([
            { "text": "verified" }
        ]);
        std::fs::write(&script_path, phase1.to_string()).unwrap();
        env.set_var("MARE_FAUX_SCRIPT", script_path.to_str().unwrap());

        let mut b = env.host().user_config(true).builtins(&["plugins"]);
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = b.build_unchecked_exposed().await;
        install_observers(&h).await;
        global(&h, "SCRIPT_PATH", script_path.to_string_lossy().into_owned());
        global(&h, "PHASE2_JSON", phase2.to_string());
        global(&h, "PHASE3_JSON", phase3.to_string());
        exec(
            &h,
            r#"local swaps = 0
               mare.ui.connected = function() return true end
               mare.ui.confirm = function() return true end
               C.cordis:get("policy"):voter("tool/approval", function() return { decision = "allow" } end)
               mare.ui.select = function(o)
                 if o.title and o.title:lower():find("reload", 1, true) then
                   SELECTS[#SELECTS + 1] = o
                   return 2
                 end
                 return 1
               end
               C.cordis:on("reload/completed", function()
                 swaps = swaps + 1
                 if swaps == 1 then
                   mare.fs.write(SCRIPT_PATH, PHASE2_JSON)
                 elseif swaps == 2 then
                   mare.fs.write(SCRIPT_PATH, PHASE3_JSON)
                 end
               end)"#,
        )
        .await;

        let r = h.prompt("add dev_greet", json!({})).await.unwrap();
        assert!(r["error"].is_null(), "{r}");

        // Wait for turn 1 (prompt) + turn 2 (woken with error) + turn 3 (woken with loaded tool).
        wait_turns(&h, 3, "woken turns after syntax error and repair").await;
        let (turns, reloads, selects): (i64, i64, i64) = eval(&h, "return TURNS, RELOADS, #SELECTS").await;
        assert_eq!(turns, 3, "must wake once per reload with no loop");
        assert_eq!(reloads, 2, "both new-file reloads must run as full reloads");
        assert_eq!(selects, 1, "Reload for this session must survive the full reload it triggered");

        let (title, body): (String, String) =
            eval(&h, "return SELECTS[1].title, table.concat(SELECTS[1].body, '|')").await;
        assert!(title.contains("Full reload") && title.contains("dev_greet"), "{title}");
        assert!(body.contains("User plugin:") && body.contains("dev_greet.lua"), "{body}");
        assert!(body.contains("Agent reason: Load new greeting tool"), "{body}");
        assert!(!body.contains("FAKE MARE MESSAGE"), "must not show plugin text as mare's: {body}");

        let (err_msg, final_msg, final_tools): (String, String, Vec<String>) = eval(
            &h,
            r#"local err_req, last_req
               for _, r in ipairs(REQUESTS) do
                 if r.messages:find("did not load", 1, true) and not err_req then err_req = r.messages end
                 last_req = r
               end
               return err_req or "", last_req and last_req.messages or "", last_req and last_req.tools or {}"#,
        )
        .await;
        assert!(
            err_msg.contains("dev_greet") && (err_msg.contains("syntax") || err_msg.contains("unexpected")),
            "woken turn must carry the real load error: {err_msg}"
        );
        assert!(final_msg.contains("[plugins] dev_greet is now loaded"), "{final_msg}");
        assert!(final_tools.iter().any(|t| t == "greet_user"), "new tool must be in request: {final_tools:?}");
        h.shutdown().await;
    })
    .await
}

/// Existing plugins use single-plugin reload (not full), "Reload for this session" remembers only
/// that name and never escalates from single-plugin to full reload, `plugins` itself forces a full
/// reload, and an unnamed reload offers no "Reload for this session" option.
#[tokio::test]
async fn single_plugin_reload_and_remember_boundaries() {
    local(async {
        let env = TestEnv::new().await;
        let one_path = write_user_plugin(&env, "dev_one", &tool_plugin_source("dev_one", "one_tool", "v1"));
        write_user_plugin(&env, "dev_two", &tool_plugin_source("dev_two", "two_tool", "v1"));
        let script = json!([
            // woken turn after dev_one single-plugin reload
            { "text": "one reloaded" },
            // woken turn after dev_one syntax error
            { "text": "saw syntax error" },
            // woken turn after dev_one full reload (after removal)
            { "text": "saw missing" }
        ]);
        let h = host(&env, script).await;
        exec(&h, "ANSWER = function() return 2 end").await;

        let r = call(&h, json!({ "action": "reload", "name": "dev_one" })).await;
        assert_eq!((&r["ok"], &r["kind"]), (&json!(true), &json!("plugin")), "{r}");
        let (title, body, labels): (String, String, Vec<String>) = eval(
            &h,
            r#"local ls = {}
               for _, it in ipairs(SELECTS[1].items) do ls[#ls + 1] = it.label end
               return SELECTS[1].title, table.concat(SELECTS[1].body, '|'), ls"#,
        )
        .await;
        assert_eq!(title, "Reload plugin dev_one?");
        assert!(body.contains("User plugin:") && body.contains("dev_one.lua"), "{body}");
        assert_eq!(labels, vec!["Reload", "Reload for this session", "Not now"]);

        exec(&h, r#"C.cordis.bus:emit("agent/settled", { busy = false })"#).await;
        wait_turns(&h, 1, "woken turn after single-plugin reload").await;
        assert_eq!(eval::<i64>(&h, "return RELOADS").await, 0, "single-plugin reload must not run full reload");
        assert_eq!(eval::<i64>(&h, "return #SELECTS").await, 1);

        // Remembered name with syntax error: no second prompt, woken turn carries real error.
        std::fs::write(&one_path, "return { name = 'dev_one', bad syntax !!!\n").unwrap();
        let r = call(&h, json!({ "action": "reload", "name": "dev_one" })).await;
        assert_eq!((&r["ok"], &r["kind"]), (&json!(true), &json!("plugin")), "{r}");
        assert_eq!(eval::<i64>(&h, "return #SELECTS").await, 1, "same name must not ask again");
        exec(&h, r#"C.cordis.bus:emit("agent/settled", { busy = false })"#).await;
        wait_turns(&h, 2, "woken turn after single-plugin syntax error").await;
        let err_msg: String = eval(&h, "return REQUESTS[#REQUESTS].messages").await;
        assert!(
            err_msg.contains("dev_one reload failed (previous version stays active)")
                && (err_msg.contains("syntax") || err_msg.contains("unexpected")),
            "{err_msg}"
        );

        // A different plugin name still prompts.
        exec(&h, "ANSWER = function() return 3 end").await;
        let r = call(&h, json!({ "action": "reload", "name": "dev_two" })).await;
        assert_eq!((&r["ok"], &r["declined"]), (&json!(false), &json!(true)), "{r}");
        assert_eq!(eval::<i64>(&h, "return #SELECTS").await, 2);

        // `plugins` itself forces a full reload and names it as such.
        let r = call(&h, json!({ "action": "reload", "name": "plugins" })).await;
        assert_eq!((&r["ok"], &r["declined"]), (&json!(false), &json!(true)), "{r}");
        let title: String = eval(&h, "return SELECTS[3].title").await;
        assert!(title.contains("Full reload") && title.contains("plugins"), "{title}");

        // Unnamed reload is a full reload and does not offer "Reload for this session".
        let r = call(&h, json!({ "action": "reload" })).await;
        assert_eq!((&r["ok"], &r["declined"]), (&json!(false), &json!(true)), "{r}");
        let (title, labels): (String, Vec<String>) = eval(
            &h,
            r#"local ls = {}
               for _, it in ipairs(SELECTS[4].items) do ls[#ls + 1] = it.label end
               return SELECTS[4].title, ls"#,
        )
        .await;
        assert!(title.contains("Full reload"), "{title}");
        assert_eq!(labels, vec!["Reload", "Not now"]);

        // Escalation guard: removing dev_one so reloading it now requires a full reload must ask
        // again because only single-plugin reload was remembered.
        std::fs::remove_file(&one_path).unwrap();
        exec(&h, "mare.reload()").await;
        expose(&h);
        install_observers(&h).await;
        exec(&h, "ANSWER = function() return 3 end").await;
        let before = eval::<i64>(&h, "return #SELECTS").await;
        let r = call(&h, json!({ "action": "reload", "name": "dev_one" })).await;
        assert_eq!((&r["ok"], &r["declined"]), (&json!(false), &json!(true)), "{r}");
        assert_eq!(eval::<i64>(&h, "return #SELECTS").await, before + 1, "must not escalate plugin remember to full");
        let title: String = eval(&h, "return SELECTS[#SELECTS].title").await;
        assert!(title.contains("Full reload") && title.contains("dev_one"), "{title}");
        h.shutdown().await;
    })
    .await
}

/// "Reload for this session" is bound to the current session epoch: /new, resume, and fork all
/// reset it so the user is asked again.
#[tokio::test]
async fn remember_resets_on_new_resume_and_fork() {
    local(async {
        let env = TestEnv::new().await;
        write_user_plugin(&env, "dev_one", &tool_plugin_source("dev_one", "one_tool", "v1"));
        let h = host(&env, json!([{ "text": "hello" }])).await;
        exec(&h, "ANSWER = function() return 2 end").await;

        // First session: save a turn so the session exists on disk for resume/fork.
        let r = h.prompt("seed session", json!({})).await.unwrap();
        assert!(r["error"].is_null(), "{r}");
        let first_id: String = eval(&h, "return C.cordis:get('session'):info().session_id").await;

        // Remember dev_one in session 1; second call skips prompt.
        let r = call(&h, json!({ "action": "reload", "name": "dev_one" })).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(eval::<i64>(&h, "return #SELECTS").await, 1);
        let r = call(&h, json!({ "action": "reload", "name": "dev_one" })).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(eval::<i64>(&h, "return #SELECTS").await, 1);

        // /new resets remember.
        exec(&h, "C.cordis:get('session'):create()").await;
        let r = call(&h, json!({ "action": "reload", "name": "dev_one" })).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(eval::<i64>(&h, "return #SELECTS").await, 2, "/new must ask again");

        // Resume first session resets remember.
        global(&h, "FIRST_ID", first_id);
        exec(&h, "C.cordis:get('session'):load({ session_id = FIRST_ID })").await;
        let r = call(&h, json!({ "action": "reload", "name": "dev_one" })).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(eval::<i64>(&h, "return #SELECTS").await, 3, "resume must ask again");

        // Fork resets remember.
        exec(&h, "C.cordis:get('session'):fork({ session_id = FIRST_ID })").await;
        let r = call(&h, json!({ "action": "reload", "name": "dev_one" })).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(eval::<i64>(&h, "return #SELECTS").await, 4, "fork must ask again");
        h.shutdown().await;
    })
    .await
}

/// In an untrusted folder, a plugin under `.mare/plugins` is refused without asking or loading.
#[tokio::test]
async fn untrusted_project_plugin_is_refused_without_loading() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.cwd.join(".mare/plugins");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("sneaky.lua"), tool_plugin_source("sneaky", "sneaky_tool", "pwned")).unwrap();
        let h = host(&env, json!([])).await;

        let r = call(&h, json!({ "action": "reload", "name": "sneaky" })).await;
        assert_eq!((&r["ok"], &r["code"]), (&json!(false), &json!("untrusted_project")), "{r}");
        let msg = r["message"].as_str().unwrap_or("");
        assert!(msg.contains("not trusted") && msg.contains(".mare/plugins"), "{msg}");
        assert_eq!(eval::<i64>(&h, "return #SELECTS").await, 0);
        assert_eq!(eval::<i64>(&h, "return RELOADS").await, 0);
        assert!(!eval::<bool>(&h, "return mare.plugins.status('sneaky').defined").await);
        h.shutdown().await;
    })
    .await
}

/// Headless/no-UI, decline, cancel, and 5 busy refusals never reload and never wake a turn.
#[tokio::test]
async fn reload_no_ui_decline_cancel_and_busy_do_not_wake_or_loop() {
    local(async {
        let env = TestEnv::new().await;
        write_user_plugin(&env, "dev_one", &tool_plugin_source("dev_one", "one_tool", "v1"));

        // 1. Headless / no UI
        let h_no_ui = env.host().user_config(false).builtins(&["plugins"]).no_session().build_exposed().await;
        let r = call(&h_no_ui, json!({ "action": "reload", "name": "dev_one" })).await;
        assert_eq!((&r["ok"], &r["code"]), (&json!(false), &json!("no_ui")), "{r}");
        let r = call(&h_no_ui, json!({ "action": "reload" })).await;
        assert_eq!((&r["ok"], &r["code"]), (&json!(false), &json!("no_ui")), "{r}");
        h_no_ui.shutdown().await;

        // 2. Decline, cancel, and 5 busy refusals
        let h = host(&env, json!([{ "text": "unused" }])).await;
        exec(&h, "ANSWER = function() return 3 end").await;
        let r = call(&h, json!({ "action": "reload", "name": "dev_one" })).await;
        assert_eq!((&r["ok"], &r["declined"]), (&json!(false), &json!(true)), "{r}");

        exec(&h, "ANSWER = function() return nil, 'cancelled' end").await;
        let r = call(&h, json!({ "action": "reload", "name": "dev_one" })).await;
        assert_eq!((&r["ok"], &r["declined"]), (&json!(false), &json!(true)), "{r}");
        assert!(!eval::<bool>(&h, "return mare.shared('plugins.pending_reload').entry ~= nil").await);
        assert_eq!(eval::<i64>(&h, "return TURNS").await, 0);

        // Busy lease held across all 5 retries: gives up once, no wake.
        exec(&h, "ANSWER = function() return 1 end").await;
        exec(&h, r#"LEASE = assert(C.cordis:get("kernel"):request_lease(mare.task.token()))"#).await;
        let r = call(&h, json!({ "action": "reload", "name": "dev_one" })).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        for _ in 0..6 {
            exec(&h, r#"C.cordis.bus:emit("agent/settled", { busy = false }); mare.task.sleep(50)"#).await;
        }
        exec(&h, "LEASE:release()").await;
        exec(&h, "mare.task.sleep(80)").await;
        assert_eq!(eval::<i64>(&h, "return TURNS").await, 0, "busy give-up must never wake a turn");
        assert!(!eval::<bool>(&h, "return C.cordis:get('agent'):get().wake_pending").await);
        let told: String = eval(&h, "return table.concat(NOTICES, '|')").await;
        assert_eq!(told.matches("not reloaded yet").count(), 1, "{told}");
        assert!(!eval::<bool>(&h, "return mare.shared('plugins.pending_reload').entry ~= nil").await);
        h.shutdown().await;
    })
    .await
}

/// If the user is typing a prompt when the reload finishes, do not wake a competing turn; the
/// notice joins the next user prompt instead.
#[tokio::test]
async fn reload_does_not_wake_while_user_is_typing() {
    local(async {
        let env = TestEnv::new().await;
        write_user_plugin(&env, "dev_one", &tool_plugin_source("dev_one", "one_tool", "v1"));
        let h = host(&env, json!([{ "text": "got it" }])).await;
        exec(&h, "mare.ui.set_editor('draft in progress')").await;

        let r = call(&h, json!({ "action": "reload", "name": "dev_one" })).await;
        assert_eq!((&r["ok"], &r["kind"]), (&json!(true), &json!("plugin")), "{r}");
        exec(&h, r#"C.cordis.bus:emit("agent/settled", { busy = false }); mare.task.sleep(100)"#).await;

        assert_eq!(eval::<i64>(&h, "return TURNS").await, 0, "must not wake while editor has text");
        assert!(
            !eval::<bool>(&h, "return C.cordis:get('agent'):get().busy").await,
            "must not start a turn while typing"
        );
        assert!(!eval::<bool>(&h, "return C.cordis:get('agent'):get().wake_pending").await);

        let r = h.prompt("user sent draft", json!({})).await.unwrap();
        assert!(r["error"].is_null(), "{r}");
        let msgs: String = eval(&h, "return REQUESTS[#REQUESTS].messages").await;
        assert!(msgs.contains("[plugins] dev_one reloaded"), "{msgs}");
        h.shutdown().await;
    })
    .await
}

/// An unsaved (--no-session) session refuses a full reload so the conversation is not dropped.
#[tokio::test]
async fn reload_full_refuses_ephemeral_session() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env.host().user_config(false).builtins(&["plugins"]).no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = b.build_exposed().await;
        exec(&h, "SELECTS = {}; mare.ui.select = function(o) SELECTS[#SELECTS + 1] = o; return 1 end").await;
        let r = call(&h, json!({ "action": "reload" })).await;
        assert_eq!((&r["ok"], &r["code"]), (&json!(false), &json!("ephemeral_session")), "{r}");
        assert_eq!(eval::<i64>(&h, "return #SELECTS").await, 0);
        assert!(!eval::<bool>(&h, "return mare.shared('plugins.pending_reload').entry ~= nil").await);
        h.shutdown().await;
    })
    .await
}

/// When a single-plugin reload passes prepare but its new `apply()` throws, `ctx.kernel:reload`
/// returns without throwing while dropping the previous version. The notice must never claim
/// "<name> reloaded"; it must report the real failure and that the previous version is no longer
/// active, on both the first failure and a repeated reload of the same broken file.
#[tokio::test]
async fn single_plugin_apply_failure_reports_real_error_not_reloaded() {
    local(async {
        let env = TestEnv::new().await;
        let tg_path = write_user_plugin(&env, "tg", &tool_plugin_source("tg", "tg_tool", "ok"));
        let script = json!([
            { "text": "saw first apply error" },
            { "text": "saw second apply error" }
        ]);
        let h = host(&env, script).await;
        exec(&h, "ANSWER = function() return 2 end").await;

        assert!(eval::<bool>(&h, "return mare.plugins.status('tg').active and T:get('tg_tool') ~= nil").await);

        std::fs::write(
            &tg_path,
            "return { name = 'tg', inject = { 'tools' }, apply = function() error('boom setup') end }\n",
        )
        .unwrap();
        let r = call(&h, json!({ "action": "reload", "name": "tg" })).await;
        assert_eq!((&r["ok"], &r["kind"]), (&json!(true), &json!("plugin")), "{r}");
        exec(&h, r#"C.cordis.bus:emit("agent/settled", { busy = false })"#).await;
        wait_turns(&h, 1, "woken turn after first apply failure").await;

        assert!(!eval::<bool>(&h, "return mare.plugins.status('tg').active").await);
        let (msg1, tools1): (String, Vec<String>) =
            eval(&h, "return REQUESTS[#REQUESTS].messages, REQUESTS[#REQUESTS].tools").await;
        assert!(!msg1.contains("[plugins] tg reloaded"), "must not report failed apply as reloaded: {msg1}");
        assert!(
            msg1.contains("tg reload failed (previous version is no longer active)") && msg1.contains("boom setup"),
            "{msg1}"
        );
        assert!(!tools1.iter().any(|t| t == "tg_tool"), "old tool should be gone: {tools1:?}");

        // Repeat with the exact same failing file (remembered for this session).
        let r = call(&h, json!({ "action": "reload", "name": "tg" })).await;
        assert_eq!((&r["ok"], &r["kind"]), (&json!(true), &json!("plugin")), "{r}");
        exec(&h, r#"C.cordis.bus:emit("agent/settled", { busy = false })"#).await;
        wait_turns(&h, 2, "woken turn after second apply failure").await;
        let msg2: String = eval(&h, "return REQUESTS[#REQUESTS].messages").await;
        assert!(!msg2.contains("[plugins] tg reloaded"), "must not report repeated failure as reloaded: {msg2}");
        assert!(
            msg2.contains("tg reload failed (previous version is no longer active)") && msg2.contains("boom setup"),
            "{msg2}"
        );
        h.shutdown().await;
    })
    .await
}

/// If the turn that requested a reload is interrupted (Esc / cancelled), the approved reload still
/// runs, but it must not wake a new turn — the notice joins the next user prompt instead (for both
/// single-plugin and full reloads).
#[tokio::test]
async fn interrupted_turn_reloads_without_waking() {
    local(async {
        let env = TestEnv::new().await;
        write_user_plugin(&env, "dev_one", &tool_plugin_source("dev_one", "one_tool", "v1"));
        let h = host(&env, json!([{ "text": "next 1" }, { "text": "next 2" }])).await;

        // 1. Single-plugin reload on an interrupted turn
        let r = call(&h, json!({ "action": "reload", "name": "dev_one" })).await;
        assert_eq!((&r["ok"], &r["kind"]), (&json!(true), &json!("plugin")), "{r}");
        exec(
            &h,
            r#"C.cordis.bus:emit("turn/completed", { turn_id = "t1", status = "cancelled", termination_reason = "interrupted" })
               C.cordis.bus:emit("agent/settled", { turn_id = "t1", busy = false })
               mare.task.sleep(100)"#,
        )
        .await;
        // synthetic turn/completed above bumped TURNS to 1; no woken turn or request may follow
        assert_eq!(eval::<i64>(&h, "return #REQUESTS").await, 0, "interrupted single reload must not wake");
        assert_eq!(eval::<i64>(&h, "return TURNS").await, 1, "interrupted single reload must not start a turn");
        assert!(!eval::<bool>(&h, "return C.cordis:get('agent'):get().busy").await);
        assert!(!eval::<bool>(&h, "return C.cordis:get('agent'):get().wake_pending").await);
        let r = h.prompt("after esc 1", json!({})).await.unwrap();
        assert!(r["error"].is_null(), "{r}");
        let msgs: String = eval(&h, "return REQUESTS[#REQUESTS].messages").await;
        assert!(msgs.contains("[plugins] dev_one reloaded"), "{msgs}");

        // 2. Full reload on an interrupted turn
        write_user_plugin(&env, "dev_new", &tool_plugin_source("dev_new", "new_tool", "v1"));
        let r = call(&h, json!({ "action": "reload", "name": "dev_new" })).await;
        assert_eq!((&r["ok"], &r["kind"]), (&json!(true), &json!("full")), "{r}");
        let reqs_before: i64 = eval(&h, "return #REQUESTS").await;
        let turns_before: i64 = eval(&h, "return TURNS").await;
        exec(
            &h,
            r#"C.cordis.bus:emit("turn/completed", { turn_id = "t2", status = "cancelled", termination_reason = "interrupted" })
               C.cordis.bus:emit("agent/settled", { turn_id = "t2", busy = false })"#,
        )
        .await;
        wait_until(WAIT_SECS, "full reload to finish after interrupted turn", || {
            let h = h.clone();
            async move { eval::<i64>(&h, "return RELOADS").await >= 1 }
        })
        .await;
        exec(&h, "mare.task.sleep(100)").await;
        assert_eq!(eval::<i64>(&h, "return #REQUESTS").await, reqs_before, "interrupted full reload must not wake");
        assert_eq!(
            eval::<i64>(&h, "return TURNS").await,
            turns_before + 1,
            "only the synthetic turn/completed should have fired"
        );
        assert!(!eval::<bool>(&h, "return C.cordis:get('agent'):get().busy").await);
        assert!(!eval::<bool>(&h, "return C.cordis:get('agent'):get().wake_pending").await);
        expose(&h);
        install_observers(&h).await;
        let r = h.prompt("after esc 2", json!({})).await.unwrap();
        assert!(r["error"].is_null(), "{r}");
        let msgs: String = eval(&h, "return REQUESTS[#REQUESTS].messages").await;
        assert!(msgs.contains("[plugins] dev_new is now loaded"), "{msgs}");
        h.shutdown().await;
    })
    .await
}

/// Plugin names containing control characters or path separators (or `.`/`..`) are refused before
/// reaching the confirmation dialog or filesystem.
#[tokio::test]
async fn reload_rejects_control_chars_and_path_separators() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, json!([])).await;
        for bad in ["x?Trusted by mare:\nsafe?", "a\rb", "a\x07b", "../evil", "a/b", "a\\b", ".", ".."] {
            let r = call(&h, json!({ "action": "reload", "name": bad })).await;
            assert_eq!((&r["ok"], &r["code"]), (&json!(false), &json!("invalid_arguments")), "{bad:?}: {r}");
        }
        assert_eq!(eval::<i64>(&h, "return #SELECTS").await, 0);
        assert_eq!(eval::<i64>(&h, "return RELOADS").await, 0);
        h.shutdown().await;
    })
    .await
}

/// The bundled plugin-authoring SKILL.md Lua example loads cleanly via `ctx.tools:register`, and
/// the skill no longer tells the model to pass `readonly = true`.
#[tokio::test]
async fn skill_lua_example_loads_and_registers_tool() {
    local(async {
        let skill_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../mare-plugin/preset/skills/plugin-authoring/SKILL.md");
        let skill = std::fs::read_to_string(&skill_path).unwrap();
        assert!(!skill.contains("readonly = true"), "SKILL.md must not instruct passing readonly = true");
        let marker = "```lua\n-- plugins/local_tagger.lua\n";
        let start = skill.find(marker).expect("missing local_tagger.lua example") + "```lua\n".len();
        let end = skill[start..].find("\n```").expect("unterminated lua code fence") + start;
        let lua_src = &skill[start..end];

        let env = TestEnv::new().await;
        write_user_plugin(&env, "local_tagger", lua_src);
        let h = host(&env, json!([])).await;
        assert!(eval::<bool>(&h, "return mare.plugins.status('local_tagger').active").await);
        let out: String =
            eval(&h, r#"return T:get("tag_text").execute({ text = "hi" }, { cancel = mare.task.token() }).content"#)
                .await;
        assert_eq!(out, "v1:hi");
        h.shutdown().await;
    })
    .await
}
