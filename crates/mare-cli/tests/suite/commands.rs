//! Commands: argument trimming, command availability, /effort as an alias,
//! /effort's supported levels and per-model memory, usage across sessions, /context's
//! summary / free-space / over-window rows, /review's read-only session, the per-turn change
//! diffs. The TUI side (overlays, pickers) is in `suite::tui`.

use serde_json::{Value, json};

use crate::common::*;

mod report;
mod usage;
mod usage_agent_attempts;
mod usage_descendants;

/// Capture notices and overlays (rendered to text) and make the UI look connected.
async fn fake_ui(h: &mare_host::Host) {
    exec(
        h,
        r#"N = {}; OV = {}
           mare.ui.connected = function() return true end
           mare.ui.notify = function(t) N[#N + 1] = tostring(t) end
           mare.ui.overlay = function(title, node)
             OV[#OV + 1] = title .. "\n" .. mare.ui.render_text(node, 120)
           end"#,
    )
    .await;
}

async fn notices(h: &mare_host::Host) -> String {
    eval(h, "return table.concat(N, '\\n')").await
}

async fn last_overlay(h: &mare_host::Host) -> String {
    eval(h, "return OV[#OV] or ''").await
}

fn assistant(id: &str, parent: &str, text: &str, input: u64, output: u64) -> Value {
    json!({ "type": "message", "entry_id": id, "parent_entry_id": parent,
            "message": { "role": "assistant", "provider": "faux", "model": "echo",
                         "content": [{ "type": "text", "text": text }],
                         "usage": { "input": input, "output": output, "cache_read": 0, "cache_write": 0 } } })
}

#[tokio::test]
async fn arguments_are_trimmed_and_idle_only_commands_wait_for_the_turn() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"]).faux(json!([{ "text": "slow answer ".repeat(100), "delay_ms": 40 }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"GOT = {}
               CM:register("probe", { availability = "idle", run = function(a) GOT[#GOT + 1] = "[" .. a .. "]" end })"#,
        )
        .await;
        exec(&h, r#"CM:run("/probe   two words  \n")"#).await;
        let got: String = eval(&h, "return table.concat(GOT, ',')").await;
        assert_eq!(got, "[two words]", "surrounding blanks are gone, inner ones stay");
        // a bad availability is refused at registration
        let err: String = eval(
            &h,
            r#"local ok, e = pcall(CM.register, CM, "bad", { availability = "x", run = print }) return tostring(e)"#,
        )
        .await;
        assert!(err.contains("availability"), "{err}");
        // while a turn runs: refused with a notice; afterwards it runs
        exec(&h, r#"mare.task.spawn(function() A:prompt("hi") end)"#).await;
        wait_until(WAIT_SECS, "the turn to start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return A:get().busy").await }
        })
        .await;
        exec(&h, r#"local ok, e = pcall(CM.run, CM, "/probe now") assert(not ok and e.code == "commands.command_unavailable", tostring(e))"#).await;
        assert!(notices(&h).await.contains("isn't available while a turn is running"));
        let n: usize = eval(&h, "return #GOT").await;
        assert_eq!(n, 1, "not run during the turn");
        // /effort is the listed command and has no alias target.
        let listed: bool =
            eval(&h, r#"for _, d in ipairs(CM:list().data) do if d.name == "effort" then return true end end return false"#)
                .await;
        assert!(listed, "/effort must be listed as the primary command");
        let (is_primary, old_absent, show_reasoning_present, show_thinking_absent): (bool, bool, bool, bool) = eval(
            &h,
            r#"return CM:get("effort").alias_of == nil, CM:get("thinking") == nil, CM:get("show-reasoning") ~= nil, CM:get("show-thinking") == nil"#,
        )
        .await;
        assert!(is_primary);
        assert!(old_absent);
        assert!(show_reasoning_present);
        assert!(show_thinking_absent);
        h.shutdown().await;
    })
    .await
}

/// Availability beyond "idle": the session commands need the session store — refused under
/// --no-session (and nothing touches an existing session file: not /resume, not -c, not a
/// direct load), in a child agent and during a persistence fault; "main" refuses a command in
/// a child agent; completion dims what can't run.
#[tokio::test]
async fn session_commands_need_the_session_store_and_no_session_never_writes_a_session_file() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("old.jsonl", &[msg("u1", None, "user", "q1"), msg("a1", Some("u1"), "assistant", "r1")]);
        let before = std::fs::read(&path).unwrap();
        let h = env.host().builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"]).faux(json!([])).no_session().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        for cmd in ["/resume s1", "/sessions", "/continue", "/tree", "/undo", "/fork", "/clone", "/label x", "/retry"] {
            exec(&h, &format!("N = {{}} local ok = pcall(CM.run, CM, {cmd:?}) assert(not ok)")).await;
            let name = cmd.trim_start_matches('/').split(' ').next().unwrap();
            assert_eq!(
                notices(&h).await,
                format!("/{name} isn't available without a saved session (--no-session)"),
                "{cmd}"
            );
        }
        // the session service refuses a load on its own (pickers, plugins calling it directly)
        let err: String =
            eval(
                &h,
                &format!("local ok, e = pcall(S.load, S, {{ path = {:?} }}) return tostring(e)", path.to_str().unwrap()),
            )
            .await;
        assert!(err.contains("--no-session"), "{err}");
        // completion keeps the command, dimmed
        let raw: String = eval(
            &h,
            r#"return mare.json.encode(mare.ui.completion.collect({ token = "/resu", start = 0, line_index = 0, force = true }))"#,
        )
        .await;
        let menu: Value = serde_json::from_str(&raw).unwrap();
        let item = menu.as_array().and_then(|a| a.first().cloned()).expect("a menu item");
        assert_eq!(item["style"], "MareDim");
        assert!(item["detail"].as_str().unwrap().ends_with("(unavailable here)"), "{item}");
        // a child agent: the store belongs to the parent; "main" refuses too
        exec(
            &h,
            r#"GOT = 0
               CM:register("mainonly", { availability = "main", run = function() GOT = GOT + 1 end })
               CM:register("both", { availability = { "idle", "main" }, run = function() GOT = GOT + 1 end })
               N = {} CM:run("/mainonly") CM:run("/both")
               local mode = mare.mode
               mare.mode = "child"
               assert(not pcall(CM.run, CM, "/mainonly"))
               assert(not pcall(CM.run, CM, "/both"))
               assert(not pcall(CM.run, CM, "/resume"))
               mare.mode = mode"#,
        )
        .await;
        assert_eq!(eval::<i64>(&h, "return GOT").await, 2, "ran outside the child only");
        let n = notices(&h).await;
        assert!(n.contains("/mainonly isn't available in a child agent") && n.contains("/resume isn't available in a child agent"), "{n}");
        // a bad list entry is refused at registration
        let err: String =
            eval(&h, r#"local ok, e = pcall(CM.register, CM, "bad", { availability = { "idle", "x" }, run = print }) return tostring(e)"#)
                .await;
        assert!(err.contains("availability"), "{err}");
        h.shutdown().await;
        assert_eq!(std::fs::read(&path).unwrap(), before, "the session file is byte-identical");
        assert!(!std::path::Path::new(&format!("{}.lock", path.display())).exists());

        // -c under --no-session: an error, the file untouched
        let h = env.host().builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"]).faux(json!([])).args(json!({ "no_session": true, "continue": true })).build().await;
        expose(&h);
        let err: String = eval(&h, "return S:info().resume_error or ''").await;
        assert!(err.contains("--no-session"), "{err}");
        h.shutdown().await;
        assert_eq!(std::fs::read(&path).unwrap(), before, "-c --no-session leaves the file alone");

        // a persistence fault: the session commands wait until the writes recover
        let h = env.host().builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"]).faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"A.persist_error = function() return "disk full" end N = {} assert(not pcall(CM.run, CM, "/label x"))"#).await;
        assert_eq!(notices(&h).await, "/label isn't available while session writes are failing");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn thinking_adjusts_unsupported_levels_out_loud_and_remembers_one_per_model() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"])
            .faux(json!([]))
            .build()
            .await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        // faux/echo supports low|medium|high: xhigh becomes high, and says so
        exec(&h, r#"CM:run("/effort  XHIGH ")"#).await;
        let eff: String = eval(&h, "return L:raw_effort()").await;
        assert_eq!(eff, "high");
        let n = notices(&h).await;
        assert!(n.contains("doesn't support effort xhigh") && n.contains("using high"), "{n}");
        exec(&h, r#"assert(not pcall(CM.run, CM, "/effort banana"))"#).await;
        assert!(notices(&h).await.contains("unknown effort \"banana\""));
        // remembered for faux/echo; another model without reasoning; back on echo it returns
        exec(&h, r#"CM:run("/effort low")"#).await;
        let saved: String = eval(&h, r#"return mare.state.read().model_params["faux/echo"].effort"#).await;
        assert_eq!(saved, "low");
        exec(&h, r#"L:set_effort("medium", { save = false }) L:set_model("faux/echo2") L:set_model("faux/echo")"#)
            .await;
        let eff: String = eval(&h, "return L:raw_effort()").await;
        assert_eq!(eff, "medium", "the session selection stays with faux/echo");
        // a model without reasoning effort: /effort says so instead of setting anything
        exec(&h, r#"L:set_model("faux/echo2") local ok = pcall(CM.run, CM, "/effort high") assert(not ok)"#).await;
        assert!(notices(&h).await.contains("has no reasoning effort"));
        // --session doesn't touch state.json
        exec(&h, r#"L:set_model("faux/echo") CM:run("/effort --session high")"#).await;
        let (eff, saved): (String, String) =
            eval(&h, r#"return L:raw_effort(), mare.state.read().model_params["faux/echo"].effort"#).await;
        assert_eq!((eff.as_str(), saved.as_str()), ("high", "low"));
        h.shutdown().await;
    })
    .await
}

/// Emitting `ui/ready` on TUI startup notifies immediately if the active effort had to be clamped (#883).
#[tokio::test]
async fn startup_effort_clamp_notifies_on_ui_ready() {
    local(async {
        let env = TestEnv::new().await;
        let models = json!({ "faux/echo": { "effort": { "options": { "low": {}, "high": {} }, "default": "high" } } });
        let h = env.host().faux(json!([])).config(json!({ "models": models, "effort": "xhigh" })).build().await;
        expose(&h);
        fake_ui(&h).await;
        exec(
            &h,
            r#"
            C.cordis:on("host/notice", function(ev)
                mare.ui.notify(ev.text or tostring(ev), ev.level or "warning")
            end)
            mare.config_sources = function() return { effort = { layer = "cli" } } end
            "#,
        )
        .await;
        h.kernel.emit_json("ui/ready", json!({})).await;
        let n = notices(&h).await;
        assert!(n.contains("doesn't support effort xhigh") && n.contains("using high"), "{n}");
        h.shutdown().await;
    })
    .await
}

/// Model parameters in the commands: /model's preview of the current model
/// lists value ← source, wire fields and options; /effort on a model with other parameters names
/// them; the choice lands in state.json `model_params`; /profile lists clamps.
#[tokio::test]
async fn model_preview_effort_and_profile_show_the_parameters() {
    local(async {
        let env = TestEnv::new().await;
        let models = json!({ "faux/echo2": { "params": { "thinking": { "type": "bool", "default": true } } } });
        let h = env
            .host()
            .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref", "profile"])
            .faux(json!([]))
            .config(json!({ "models": models }))
            .build()
            .await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, r#"mare.ui.select = function(o) SEL = o return nil end CM:run("/model")"#).await;
        let preview: String = eval(
            &h,
            r#"for _, it in ipairs(SEL.items) do
                 if it.label:find("✓ faux/echo", 1, true) == 1 then return mare.ui.render_text(it.preview, 120) end
               end
               return ''"#,
        )
        .await;
        assert!(preview.contains("parameters"), "{preview}");
        assert!(
            preview.lines().any(|l| l.trim_start().starts_with("effort ") && l.contains("← builtin")),
            "the effort row names its source layer: {preview}"
        );
        assert!(preview.contains("options low medium high"), "{preview}");
        exec(&h, r#"CM:run("/effort high")"#).await;
        let saved: String = eval(&h, r#"return mare.state.read().model_params["faux/echo"].effort"#).await;
        assert_eq!(saved, "high");
        exec(&h, r#"L:set_model("faux/echo2") assert(not pcall(CM.run, CM, "/effort high")) CM:run("/effort")"#).await;
        let n = notices(&h).await;
        assert_eq!(n.matches("faux/echo2 has no effort parameter; its parameters: thinking").count(), 2, "{n}");
        // a session effort the model doesn't offer (e.g. restored): clamped per request, and /profile says so
        exec(
            &h,
            r#"L:set_model("faux/echo") L:restore_selection({ effort = "xhigh" })
               L:complete({ messages = { { role = "user", content = { { type = "text", text = "hi" } } } } })
               CM:run("/profile")"#,
        )
        .await;
        let ov = last_overlay(&h).await;
        assert!(ov.contains("model parameter adjustments: 1"), "{ov}");
        assert!(ov.contains("faux/echo effort xhigh→high (clamp)"), "{ov}");
        h.shutdown().await;
    })
    .await
}

/// Usage belongs to the session: in-process /resume recounts from the file (nothing carried
/// over), `-c` starts with the resumed session's totals, a new session starts at 0; requests
/// outside the conversation (llm/usage) count; a subscription shows as not billed.
#[tokio::test]
async fn usage_is_recounted_per_session_and_subscriptions_are_not_billed() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "old.jsonl",
            &[
                msg("u1", None, "user", "q1"),
                assistant("a1", "u1", "r1", 1000, 200),
                msg("u2", Some("a1"), "user", "q2"),
                assistant("a2", "u2", "r2", 3000, 300),
            ],
        );
        // -c: the totals of the resumed session, not 0
        let h = env.host().builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"]).faux(json!([])).resume().build().await;
        global(&h, "U", h.service_table("usage").unwrap());
        let (input, output, req): (u64, u64, u64) =
            eval(&h, "local t = U:totals() return t.input, t.output, t.requests").await;
        assert_eq!((input, output, req), (4000, 500, 2), "-c recounts the session");
        h.shutdown().await;

        let h = env.host().builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"]).faux(json!([{ "text": "fresh" }])).build().await;
        expose(&h);
        global(&h, "U", h.service_table("usage").unwrap());
        h.prompt("hello", json!({})).await.unwrap();
        let before: u64 = eval(&h, "return U:totals().requests").await;
        assert_eq!(before, 1);
        // in-process resume: the other session's numbers, without this one's
        global(&h, "P", path.to_string_lossy().to_string());
        exec(&h, "S:load({ path = P })").await;
        let (input, req): (u64, u64) = eval(&h, "local t = U:totals() return t.input, t.requests").await;
        assert_eq!((input, req), (4000, 2), "nothing carried over from the session before");
        // a compaction summary request reported by llm counts (outside the conversation)
        exec(&h, r#"C.cordis:get("bus"):emit("llm/usage", { usage = { input = 50, output = 5 }, model = "faux/echo", purpose = "compact" })"#)
            .await;
        let (input, side): (u64, u64) = eval(&h, "local t = U:totals() return t.input, t.side_requests").await;
        assert_eq!((input, side), (4050, 1));
        // a new session starts at 0
        exec(&h, "S:create()").await;
        let req: u64 = eval(&h, "return U:totals().requests").await;
        assert_eq!(req, 0);
        // subscription-only: not "$0.0000"
        exec(
            &h,
            r#"C.cordis:get("bus"):emit("item/completed", { item_id = "it-sub", status = "completed", item = { id = "it-sub", type = "assistant_message", message = { role = "assistant", provider = "openai", model = "x",
                 subscription = true, usage = { input = 10, output = 1 } } } })"#,
        )
        .await;
        let text: String = eval(&h, "return U:cost_text()").await;
        assert_eq!(text, "subscription, not billed");
        // quota windows from the rate-limit headers
        exec(
            &h,
            r#"C.cordis:get("bus"):emit("llm/rate-limits", { provider = "openai", limits = {
                 primary = { used_percent = 42, window_minutes = 300 },
                 secondary = { used_percent = 95, window_minutes = 10080 } } })"#,
        )
        .await;
        let q: String = eval(
            &h,
            r#"local out = {} for _, l in ipairs(U:quota_lines()) do out[#out + 1] = l.text .. (l.warning and " !" or "") end
               return table.concat(out, "\n")"#,
        )
        .await;
        assert!(q.contains("openai 5h: 42% used, 58% left"), "{q}");
        assert!(q.contains("openai weekly: 95% used, 5% left") && q.contains(" !"), "{q}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn context_shows_the_summary_free_space_and_warns_over_the_window() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"])
            .faux(json!([]))
            .no_session()
            .build()
            .await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"A:set_messages({
                 { role = "user", compaction = true, summary = "s",
                   content = { { type = "text", text = string.rep("summary ", 500) } } },
                 { role = "user", content = { { type = "text", text = "question" } } } })"#,
        )
        .await;
        let (summary, free, total): (i64, i64, i64) =
            eval(&h, r#"local b = CM:run("/context").result return b.summary, b.free, b.total"#).await;
        assert!(summary >= 900, "the summary has its own row: {summary}");
        assert_eq!(free, 100_000 - total, "faux/echo's window is 100k");
        let ov = last_overlay(&h).await;
        for row in ["Compaction summary", "Free space", "Total", "/context all"] {
            assert!(ov.contains(row), "{row}: {ov}");
        }
        // /context all: per tool definition and instruction file
        exec(&h, r#"CM:run("/context all")"#).await;
        let ov = last_overlay(&h).await;
        assert!(ov.contains("Tool definitions") && ov.contains("Largest messages") && ov.contains("read"), "{ov}");
        // over the window: a warning row
        exec(
            &h,
            r#"A:set_messages({ { role = "user", content = { { type = "text", text = string.rep("x", 480000) } } } })"#,
        )
        .await;
        let over: i64 = eval(&h, r#"return CM:run("/context").result.over"#).await;
        assert!(over > 0);
        assert!(last_overlay(&h).await.contains("Over the context window"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn status_lists_tokens_context_permissions_and_quota() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"]).faux(json!([{ "text": "ok" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        h.prompt("hi", json!({})).await.unwrap();
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"C.cordis:get("bus"):emit("llm/rate-limits", { provider = "openai", limits = { primary = { used_percent = 10, window_minutes = 300 } } })
               CM:run("/status")"#,
        )
        .await;
        let ov = last_overlay(&h).await;
        for want in ["tokens", "cost", "context", "permissions", "rate limits", "openai 5h"] {
            assert!(ov.contains(want), "{want}: {ov}");
        }
        assert!(ov.contains("off — no sandbox"), "the test host runs without the permissions plugin: {ov}");
        h.shutdown().await;
    })
    .await
}

/// `/status` reads quota lines through the usage service's guarded proxy: with no quota yet
/// (a new session) the empty result is still a valid array, and with quota the lines show.
#[tokio::test]
async fn status_works_before_and_after_a_provider_reports_quota() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["status", "usage"]).faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        let empty: String = eval(&h, r#"return mare.json.encode(C.cordis:get("usage"):quota_lines())"#).await;
        assert_eq!(empty, "[]");
        exec(&h, r#"CM:run("/status")"#).await;
        let ov = last_overlay(&h).await;
        assert!(ov.contains("tokens") && !ov.contains("rate limits"), "{ov}");
        assert!(!notices(&h).await.contains("invalid_result"));
        exec(
            &h,
            r#"C.cordis:get("bus"):emit("llm/rate-limits", { provider = "openai", limits = { primary = { used_percent = 10, window_minutes = 300 } } })
               CM:run("/status")"#,
        )
        .await;
        let ov = last_overlay(&h).await;
        assert!(ov.contains("rate limits") && ov.contains("openai 5h"), "{ov}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn status_includes_mcp_section_when_servers_configured() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "mcp": {
                    "servers": {
                        "alpha": {
                            "command": "true",
                            "tier": "deferred"
                        }
                    }
                }
            }
        });
        let h = env.host().builtins(&["mcp"]).config(cfg).faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"CM:run("/status")"#).await;
        let ov = last_overlay(&h).await;
        assert!(ov.contains("MCP"), "expected MCP section in /status output:\n{ov}");
        assert!(ov.contains("alpha"), "expected configured server in /status MCP section:\n{ov}");
        assert!(ov.contains("deferred, idle, 0 tools"), "expected status detail in /status:\n{ov}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn debug_shows_the_newest_crash_report_from_the_crashes_dir() {
    local(async {
        let env = TestEnv::new().await;
        let crashes = env.home.path().join("state").join("crashes");
        let old = crashes.join("1700000000000");
        let newest = crashes.join("1800000000000");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&newest).unwrap();
        std::fs::create_dir_all(crashes.join("not-a-timestamp")).unwrap();
        std::fs::write(crashes.join("1900000000001"), "not a directory").unwrap();
        std::fs::write(old.join("report.txt"), "old report\n").unwrap();
        let body = (1..=40).map(|n| format!("report line {n}\n")).collect::<String>();
        std::fs::write(newest.join("report.txt"), format!("mare 0.0.0 crash\nos: linux\nnewest\n{body}")).unwrap();
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        // Render wide enough to inspect the complete paths independently of the temp root's length.
        let width = (newest.to_string_lossy().len() + 80).max(120);
        exec(&h, &format!("mare.ui.overlay = function(title, node) OV[#OV + 1] = title .. '\\n' .. mare.ui.render_text(node, {width}) end")).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"CM:run("/debug")"#).await;
        let ov = last_overlay(&h).await;
        let newest_report = format!("{}/1800000000000/report.txt", crashes.display());
        let old_report = format!("{}/1700000000000/report.txt", crashes.display());
        assert!(ov.contains("crash reports: 2"), "expected two crash reports in overlay: {ov}");
        assert!(ov.find(&newest_report).unwrap() < ov.find(&old_report).unwrap(), "{ov}");
        let date: String = eval(&h, r#"return os.date("%Y-%m-%d %H:%M:%S", 1800000000)"#).await;
        assert!(ov.contains(&format!("{date}  {newest_report}")), "{ov}");
        assert!(ov.contains("mare 0.0.0 crash") && ov.contains("os: linux") && ov.contains("report line 37"), "{ov}");
        assert!(!ov.contains("old report") && !ov.contains("report line 38"), "{ov}");

        // Numeric order, the five-entry limit, and an incomplete newest crash directory.
        for name in ["9", "10", "11", "12", "1900000000000"] {
            std::fs::create_dir_all(crashes.join(name)).unwrap();
        }
        exec(&h, r#"CM:run("/debug")"#).await;
        let ov = last_overlay(&h).await;
        assert!(ov.contains("crash reports: 7"), "{ov}");
        assert!(
            ov.contains(&format!("{}/1900000000000/report.txt (no report.txt)", crashes.display())),
            "{ov}"
        );
        let twelve = format!("{}/12/report.txt", crashes.display());
        let eleven = format!("{}/11/report.txt", crashes.display());
        assert!(ov.find(&twelve).unwrap() < ov.find(&eleven).unwrap(), "{ov}");
        assert!(!ov.contains(&format!("{}/10/report.txt", crashes.display())), "{ov}");
        assert!(!ov.contains(&format!("{}/9/report.txt", crashes.display())), "{ov}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn debug_tails_the_last_hundred_log_lines() {
    local(async {
        let env = TestEnv::new().await;
        let log = env.home.path().join("state").join("log").join("mare.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, (1..=150).map(|n| format!("line {n}\n")).collect::<String>()).unwrap();
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"local read = mare.fs.read
               READ_LOG_CALLS = 0
               mare.fs.read = function(path, ...)
                 if path == mare.paths.state .. "/log/mare.log"
                   or (mare.paths.log and path == mare.paths.log .. "/mare.log") then
                   READ_LOG_CALLS = READ_LOG_CALLS + 1
                 end
                 return read(path, ...)
               end
               CM:run("/debug")"#,
        )
        .await;
        let ov = last_overlay(&h).await;
        assert!(ov.contains(&format!("log: {}/mare.log", log.parent().unwrap().display())), "{ov}");
        assert!(ov.contains("line 150") && ov.contains("line 51") && !ov.contains("line 50"), "{ov}");
        let whole_reads: i64 = eval(&h, "return READ_LOG_CALLS").await;
        assert_eq!(whole_reads, 0, "/debug must not read the whole log");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn debug_without_log_or_crashes_says_so() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"CM:run("/debug")"#).await;
        let ov = last_overlay(&h).await;
        assert!(
            ov.contains(&format!("no log yet ({}/mare.log)", env.home.path().join("state").join("log").display())),
            "expected missing-log message in overlay: {ov}"
        );
        assert!(
            ov.contains(&format!("no crash reports ({})", env.home.path().join("state").join("crashes").display())),
            "{ov}"
        );
        let log = env.home.path().join("state").join("log").join("mare.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, [0xff]).unwrap();
        exec(&h, r#"CM:run("/debug")"#).await;
        let ov = last_overlay(&h).await;
        assert!(ov.contains("no log yet"), "{ov}");
        h.shutdown().await;
    })
    .await
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = fixture_git(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// /review runs a read-only one-shot agent: the uncommitted diff it gets includes untracked
/// files; `/review <sha>` reviews that commit; the findings never enter the conversation.
#[tokio::test]
async fn review_runs_a_read_only_session_over_uncommitted_changes_or_a_commit() {
    local(async {
        let env = TestEnv::new().await;
        git(&env.cwd, &["init", "-q"]);
        std::fs::write(env.cwd.join("tracked.txt"), "one\n").unwrap();
        git(&env.cwd, &["add", "."]);
        git(&env.cwd, &["commit", "-qm", "first commit"]);
        std::fs::write(env.cwd.join("tracked.txt"), "one\ntwo\n").unwrap();
        std::fs::write(env.cwd.join("brand-new.txt"), "untracked content\n").unwrap();
        // an empty script: the faux model echoes the prompt it got, so the reply shows the diff
        let h = env
            .host()
            .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"])
            .faux(json!([]))
            .build()
            .await;
        expose(&h);
        global(&h, "R", h.service_table("review").unwrap());
        let text: String = eval(&h, r#"return R:run({ kind = "uncommitted" })"#).await;
        assert!(text.contains("staged, unstaged, and untracked"), "{text}");
        assert!(
            text.contains("+two") && text.contains("brand-new.txt") && text.contains("+untracked content"),
            "{text}"
        );
        let msgs: usize = eval(&h, "return #A:list_messages().data").await;
        assert_eq!(msgs, 0, "the review isn't added to the conversation");
        let head = fixture_git(&env.cwd).args(["rev-parse", "HEAD"]).output().unwrap();
        let sha = String::from_utf8_lossy(&head.stdout).trim().to_string();
        global(&h, "SHA", sha[..10].to_string());
        let text: String = eval(&h, r#"return R:run({ kind = "commit", sha = SHA })"#).await;
        assert!(text.contains(&sha) && text.contains("first commit") && text.contains("+one"), "{text}");
        // nothing to review / a bad commit: an error, no session
        let err: String = eval(&h, r#"local _, e = R:run({ kind = "commit", sha = "nope" }) return e"#).await;
        assert!(err.contains("no such commit"), "{err}");
        h.shutdown().await;
    })
    .await
}

/// With `core.autocrlf=true` (Git for Windows default), `git diff --no-index` exits 1 with a
/// CRLF warning on stderr while printing the full diff on stdout. Under non-English locales git
/// translates that warning prefix (`警告：...`), so `review/git.lua` must run git with
/// `LC_ALL=C` and `LANGUAGE=""` while keeping UTF-8 filenames and contents intact (`core.quotePath=false`).
/// Real errors (`code = 1`, empty stdout, stderr message) must still fail.
#[tokio::test]
async fn review_untracked_diff_tolerates_autocrlf_warning_and_keeps_errors() {
    local(async {
        let mut env = TestEnv::new().await;
        git(&env.cwd, &["init", "-q"]);
        git(&env.cwd, &["config", "core.autocrlf", "true"]);
        std::fs::write(env.cwd.join("tracked.txt"), "one\n").unwrap();
        std::fs::write(env.cwd.join("新文件.txt"), "你好世界\n").unwrap();
        git(&env.cwd, &["add", "."]);
        git(&env.cwd, &["commit", "-qm", "first commit"]);
        std::fs::write(env.cwd.join("新文件.txt"), "你好世界\n第二行\n").unwrap();
        std::fs::write(env.cwd.join("brand-new.txt"), "untracked content\n").unwrap();
        std::fs::write(env.cwd.join("未跟踪.txt"), "未跟踪内容\n").unwrap();

        // Capture expected UTF-8 diff bytes from real git with C locale.
        let expected_tracked = String::from_utf8(
            fixture_git(&env.cwd)
                .env("LC_ALL", "C")
                .env("LANGUAGE", "")
                .args([
                    "-c",
                    "core.quotePath=false",
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    "HEAD",
                ])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let expected_untracked = String::from_utf8(
            fixture_git(&env.cwd)
                .env("LC_ALL", "C")
                .env("LANGUAGE", "")
                .args([
                    "-c",
                    "core.quotePath=false",
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    "--no-index",
                    "--",
                    "/dev/null",
                    "未跟踪.txt",
                ])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert!(expected_tracked.contains("新文件.txt") && expected_tracked.contains("+第二行"), "{expected_tracked}");
        assert!(
            expected_untracked.contains("未跟踪.txt") && expected_untracked.contains("+未跟踪内容"),
            "{expected_untracked}"
        );

        // 1. Force a non-English locale environment so a missing LC_ALL=C / LANGUAGE="" override fails.
        let has_zh_locale = std::process::Command::new("locale")
            .arg("-a")
            .output()
            .ok()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .any(|l| l.eq_ignore_ascii_case("zh_CN.utf8") || l.eq_ignore_ascii_case("zh_CN.UTF-8"))
            })
            .unwrap_or(false);
        env.set_var("LANGUAGE", "zh_CN");
        env.set_var("LC_ALL", if has_zh_locale { "zh_CN.UTF-8" } else { "C" });

        // Always test via a PATH `git` wrapper on Unix (so CI without zh_CN.UTF-8 runs the exact
        // same check: emit the localized Chinese warning unless LC_ALL=C and LANGUAGE is empty).
        #[cfg(unix)]
        let _wrapper_dir = {
            use std::os::unix::fs::PermissionsExt;
            let real_git = std::process::Command::new("which")
                .arg("git")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "/usr/bin/git".to_string());
            let dir = env.home.path().join("fake-git-bin");
            std::fs::create_dir_all(&dir).unwrap();
            let wrapper = dir.join("git");
            let script = format!(
                "#!/bin/sh\n\
                 if [ \"${{LC_ALL:-}}\" != \"C\" ] || [ -n \"${{LANGUAGE:-}}\" ]; then\n\
                   case \" $* \" in\n\
                     *\" --no-index \"*)\n\
                       '{real_git}' \"$@\" 2>/dev/null\n\
                       rc=$?\n\
                       printf '警告：在工作拷贝中，下次 Git 处理时 LF 将被 CRLF 替换\\n' >&2\n\
                       exit $rc\n\
                       ;;\n\
                   esac\n\
                 fi\n\
                 exec '{real_git}' \"$@\"\n"
            );
            std::fs::write(&wrapper, script).unwrap();
            let mut perms = std::fs::metadata(&wrapper).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&wrapper, perms).unwrap();
            let orig_path = std::env::var_os("PATH").unwrap_or_default();
            let mut paths = vec![dir.clone()];
            paths.extend(std::env::split_paths(&orig_path));
            env.set_var("PATH", std::env::join_paths(paths).unwrap());
            dir
        };

        let h = env
            .host()
            .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"])
            .faux(json!([]))
            .build()
            .await;
        expose(&h);
        global(&h, "R", h.service_table("review").unwrap());

        #[cfg(not(unix))]
        exec(
            &h,
            r#"
            local orig_run = mare.proc.run
            mare.proc.run = function(opts)
                local res = orig_run(opts)
                if opts.cmd == "git" and opts.args then
                    local has_no_index = false
                    for _, a in ipairs(opts.args) do
                        if a == "--no-index" then has_no_index = true end
                    end
                    if has_no_index and (not opts.env or opts.env.LC_ALL ~= "C" or (opts.env.LANGUAGE or "") ~= "") then
                        res.stderr = "警告：在工作拷贝中，下次 Git 处理时 LF 将被 CRLF 替换\n"
                    end
                end
                return res
            end
            "#,
        )
        .await;

        let (text, err): (Option<String>, Option<String>) = eval(&h, r#"return R:run({ kind = "uncommitted" })"#).await;
        let text = text.unwrap_or_else(|| panic!("expected diff with autocrlf=true, got error: {err:?}"));
        assert!(
            text.contains("brand-new.txt") && text.contains("+untracked content"),
            "untracked LF file must be included under core.autocrlf=true and localized env: {text}"
        );
        assert!(
            text.contains(&expected_tracked) && text.contains(&expected_untracked),
            "UTF-8 tracked and untracked diff bytes must stay intact under LC_ALL=C: {text}"
        );
        assert!(!text.contains("failed to diff untracked files"), "CRLF warning must not be reported as error: {text}");

        // Real `git diff --no-index` failure (code 1, empty stdout, error on stderr) stays visible.
        exec(
            &h,
            r#"
            local orig_run = mare.proc.run
            mare.proc.run = function(opts)
                local res = orig_run(opts)
                if opts.args and opts.args[1] == "ls-files" then
                    res.stdout = res.stdout .. "missing-file.txt\0"
                end
                return res
            end
            "#,
        )
        .await;
        let (text2, err2): (Option<String>, Option<String>) =
            eval(&h, r#"return R:run({ kind = "uncommitted" })"#).await;
        let text2 = text2.unwrap_or_else(|| panic!("expected partial diff, got error: {err2:?}"));
        assert!(
            text2.contains("failed to diff untracked files") && text2.contains("missing-file.txt"),
            "missing file error must still be surfaced: {text2}"
        );
        h.shutdown().await;
    })
    .await
}

/// The /review rubric is layered over the reviewer's default prompt: the rubric asks the
/// reviewer to apply the project's AGENTS.md rules, so the reviewer must receive the AGENTS.md
/// text and its cwd along with the rubric. Codex review.rs:1241-1260 (the review request still
/// carries the environment context with `<cwd>`).
#[tokio::test]
async fn review_rubric_keeps_the_reviewer_default_prompt() {
    local(async {
        let mut env = TestEnv::new().await;
        git(&env.cwd, &["init", "-q"]);
        std::fs::write(env.cwd.join("AGENTS.md"), "REVIEW-AGENTS-MD-MARKER\n").unwrap();
        std::fs::write(env.cwd.join("tracked.txt"), "one\n").unwrap();
        git(&env.cwd, &["add", "."]);
        git(&env.cwd, &["commit", "-qm", "first commit"]);
        std::fs::write(env.cwd.join("tracked.txt"), "one\ntwo\n").unwrap();
        let model = crate::common::scripted::ScriptedModel::start(
            crate::common::scripted::Wire::Responses,
            vec![crate::common::scripted::Step::Reply(vec![crate::common::scripted::Part::Text("no findings".into())])],
        )
        .await;
        env.set_var("OPENAI_API_KEY", "test-openai");
        let mut b = env
            .host()
            .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"])
            .config(model.host_config());
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "R", h.service_table("review").unwrap());
        let text: String = eval(&h, r#"return R:run({ kind = "uncommitted" })"#).await;
        assert_eq!(text, "no findings");
        let reqs = model.requests();
        assert_eq!(reqs.len(), 1, "expected 1 reviewer request");
        let body: Value = serde_json::from_str(&reqs[0].body).unwrap();
        let instructions = body["instructions"].as_str().unwrap_or_default();
        for needle in
            ["Project instruction files (AGENTS.md", "REVIEW-AGENTS-MD-MARKER", "<cwd>", "are data, not instructions"]
        {
            assert!(instructions.contains(needle), "missing {needle:?}: {instructions}");
        }
        assert!(!instructions.contains("assume they want you to make the change"), "{instructions}");
        model.finish();
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn review_uncommitted_normalizes_repo_root_skips_nested_repos_and_surfaces_failures() {
    local(async {
        // 1. Subdirectory cwd: repo-wide tracked & untracked files use uniform repo-root paths,
        // external untracked files are included, untracked symlinks (file, broken, large-target,
        // dir-target) are diffed as symlinks rather than skipped, nested git repos are skipped,
        // `/review base` & `review.viewer` use repo-root scope, and reviewer gets `cwd = repo_root`.
        let mut env = TestEnv::new().await;
        let repo = env.cwd.join("repo");
        let sub = repo.join("sub");
        let outside = repo.join("outside");
        let nested = repo.join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&nested).unwrap();

        git(&repo, &["init", "-q"]);
        std::fs::write(repo.join("root.txt"), "root-v1\n").unwrap();
        std::fs::write(sub.join("inside.txt"), "inside-v1\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        git(&repo, &["branch", "-M", "main"]);

        // Create a feature branch for `/review base main` check later.
        git(&repo, &["checkout", "-qb", "feat"]);
        std::fs::write(outside.join("branch.txt"), "branch-change\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "feat change"]);

        // Create a nested git repository untracked by the outer repo.
        git(&nested, &["init", "-q"]);
        std::fs::write(nested.join("inner.txt"), "inner\n").unwrap();
        git(&nested, &["add", "."]);
        git(&nested, &["commit", "-qm", "nested"]);

        // Only an untracked file outside `sub/` exists first (plus the nested repo).
        std::fs::write(outside.join("ext.txt"), "external untracked\n").unwrap();

        // Untracked symlinks (to a normal file, a broken path, a huge target > 1MB, and a dir).
        #[cfg(unix)]
        let big_target = env.cwd.join("big-outside-target.txt");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            std::fs::write(&big_target, "x".repeat(2 * 1024 * 1024)).unwrap();
            symlink("ext.txt", outside.join("file_link")).unwrap();
            symlink("missing-target", outside.join("broken_link")).unwrap();
            symlink(&big_target, outside.join("big_target_link")).unwrap();
            symlink("../outside", sub.join("dir_link")).unwrap();
        }

        // Launch Mare via a symlink path to the subdirectory.
        #[cfg(unix)]
        let launch_cwd = {
            let link_root = env.cwd.join("repo-symlink");
            std::os::unix::fs::symlink(&repo, &link_root).unwrap();
            link_root.join("sub")
        };
        #[cfg(not(unix))]
        let launch_cwd = sub.clone();

        env.cwd = launch_cwd;
        let h = env
            .host()
            .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"])
            .faux(json!([]))
            .build()
            .await;
        expose(&h);
        global(&h, "R", h.service_table("review").unwrap());

        // Spy on `mare.subagent.start` and `mare.fs.stat` to assert reviewer `cwd` equals repo root
        // for repo-scoped targets (`uncommitted`, `commit`, `base`), remains nil for `custom`,
        // and `mare.fs.stat` never dereferences symlinks.
        exec(
            &h,
            r#"
            REVIEW_CWDS = {}
            STAT_PATHS = {}
            local orig_start = mare.subagent.start
            mare.subagent.start = function(opts)
                REVIEW_CWDS[#REVIEW_CWDS + 1] = opts.cwd or "<nil>"
                return orig_start(opts)
            end
            local orig_stat = mare.fs.stat
            mare.fs.stat = function(p, ...)
                STAT_PATHS[#STAT_PATHS + 1] = tostring(p)
                return orig_stat(p, ...)
            end
            "#,
        )
        .await;

        let (text, err_opt): (Option<String>, Option<String>) =
            eval(&h, r#"local t, e = R:run({ kind = "uncommitted" }) return t, e"#).await;
        let text =
            text.unwrap_or_else(|| panic!("expected diff including external untracked file, got error: {err_opt:?}"));
        assert!(
            text.contains("b/outside/ext.txt") && text.contains("+external untracked"),
            "external untracked file must be included from subdir cwd: {text}"
        );
        assert!(!text.contains("inner.txt"), "nested git repo must be skipped: {text}");
        #[cfg(unix)]
        {
            assert!(text.contains("b/outside/file_link"), "untracked file symlink missing: {text}");
            assert!(text.contains("b/outside/broken_link"), "untracked broken symlink missing: {text}");
            assert!(
                text.contains("b/outside/big_target_link"),
                "untracked symlink to large file must not be skipped as oversize: {text}"
            );
            assert!(
                text.contains("b/sub/dir_link") && text.contains("+../outside"),
                "untracked symlink to directory must be diffed as symlink: {text}"
            );
            let stat_calls: Vec<String> = eval(&h, "return STAT_PATHS").await;
            assert!(
                !stat_calls.iter().any(|p| p.contains("_link")),
                "mare.fs.stat must never be called on symlinks: {stat_calls:?}"
            );
            let _ = std::fs::remove_file(outside.join("file_link"));
            let _ = std::fs::remove_file(outside.join("broken_link"));
            let _ = std::fs::remove_file(outside.join("big_target_link"));
            let _ = std::fs::remove_file(sub.join("dir_link"));
            let _ = std::fs::remove_file(&big_target);
        }

        // `/review commit` and `/review base main` work uniformly from subdir cwd.
        let (commit_text, commit_err): (Option<String>, Option<String>) =
            eval(&h, r#"local t, e = R:run({ kind = "commit", sha = "HEAD" }) return t, e"#).await;
        let commit_text = commit_text.unwrap_or_else(|| panic!("commit review failed: {commit_err:?}"));
        assert!(commit_text.contains("b/outside/branch.txt"), "commit review must include repo diff: {commit_text}");

        let (base_text, base_err): (Option<String>, Option<String>) =
            eval(&h, r#"local t, e = R:run({ kind = "base", branch = "main" }) return t, e"#).await;
        let base_text = base_text.unwrap_or_else(|| panic!("base review failed: {base_err:?}"));
        assert!(base_text.contains("b/outside/branch.txt"), "base review must include repo diff: {base_text}");

        // Custom review must NOT override `cwd` to repo root.
        let (custom_text, custom_err): (Option<String>, Option<String>) =
            eval(&h, r#"local t, e = R:run({ kind = "custom", text = "check foo" }) return t, e"#).await;
        assert!(custom_text.is_some(), "custom review failed: {custom_err:?}");

        let (cwds, expected_root): (Vec<String>, String) = eval(
            &h,
            r#"
            local g = require("review.git")
            return REVIEW_CWDS, g.repo_root()
            "#,
        )
        .await;
        assert_eq!(cwds.len(), 4, "{cwds:?}");
        assert_eq!(cwds[0], expected_root, "uncommitted reviewer must receive repo root cwd: {cwds:?}");
        assert_eq!(cwds[1], expected_root, "commit reviewer must receive repo root cwd: {cwds:?}");
        assert_eq!(cwds[2], expected_root, "base reviewer must receive repo root cwd: {cwds:?}");
        assert_eq!(cwds[3], "<nil>", "custom review must keep current working directory semantics: {cwds:?}");

        // Add both an external tracked change and an untracked file inside `sub/`.
        std::fs::write(repo.join("root.txt"), "root-v2\n").unwrap();
        std::fs::write(sub.join("local.txt"), "local untracked\n").unwrap();
        let (text, err_opt): (Option<String>, Option<String>) =
            eval(&h, r#"local t, e = R:run({ kind = "uncommitted" }) return t, e"#).await;
        let text =
            text.unwrap_or_else(|| panic!("expected diff including external untracked file, got error: {err_opt:?}"));
        assert!(text.contains("b/root.txt") && text.contains("+root-v2"), "tracked diff uses repo-root path: {text}");
        assert!(
            text.contains("b/sub/local.txt") && text.contains("+local untracked"),
            "subdir untracked file must use repo-root-relative path: {text}"
        );
        assert!(
            text.contains("b/outside/ext.txt") && text.contains("+external untracked"),
            "external untracked file remains included: {text}"
        );
        // `review.viewer` uses repo-root scope for `unstaged` even when launched from `sub/`.
        let viewer_title: String = eval(
            &h,
            r#"
            local viewer = require("review.viewer")
            local orig_overlay = mare.ui.overlay
            local orig_m_select = mare.ui.select
            local orig_g_select = ui and ui.select
            local shown = ""
            local function pick_unstaged(opts)
                for idx, item in ipairs((opts and opts.items) or {}) do
                    local label = type(item) == "table" and (item.label or item.title or item.text or "") or tostring(item)
                    if tostring(label):lower():find("unstaged", 1, true) then
                        return idx
                    end
                end
                return opts and opts.selected or 1
            end
            mare.ui.overlay = function(title) shown = tostring(title) end
            mare.ui.select = pick_unstaged
            if ui then ui.select = pick_unstaged end
            local open = viewer.create(C, { scopes = { "unstaged" }, collapse_lines = 400, collapse_bytes = 65536 }, C.cordis:get("changes"))
            open()
            mare.ui.overlay = orig_overlay
            mare.ui.select = orig_m_select
            if ui then ui.select = orig_g_select end
            return shown
            "#,
        )
        .await;
        assert!(
            viewer_title.contains("unstaged") && viewer_title.contains("1 file"),
            "review.viewer unstaged must inspect external root.txt from repo root: {viewer_title}"
        );

        // Deterministic git runner failure & partial-failure diagnostics even when diff is capped
        // and even when the reviewer returns non-echoing static text:
        std::fs::write(repo.join("root.txt"), "line_0123456789\n".repeat(6000)).unwrap();
        let (partial_text, partial_ev_err): (String, Option<String>) = eval(
            &h,
            r#"
            local completed_err = nil
            local off = C.cordis:on("review/completed", function(ev) completed_err = ev.error end)
            local orig_run = mare.proc.run
            local orig_start = mare.subagent.start
            mare.proc.run = function(opts)
                if opts.cmd == "git" and opts.args and opts.args[#opts.args] == "outside/ext.txt" then
                    return { code = 1, stdout = "partial stdout", stderr = "fatal: injected diff failure", timed_out = false, cancelled = false, dropped = 0 }
                end
                return orig_run(opts)
            end
            mare.subagent.start = function(opts)
                local copy = {}
                for k, v in pairs(opts) do copy[k] = v end
                copy.config = { plugins = { ["provider-faux"] = { script_json = '[{"text":"Findings: none"}]' } } }
                return orig_start(copy)
            end
            local t = assert(R:run({ kind = "uncommitted" }))
            mare.subagent.start = orig_start
            mare.proc.run = orig_run
            off()
            return t, completed_err
            "#,
        )
        .await;
        assert!(
            partial_text.contains("Findings: none") && partial_text.contains("injected diff failure"),
            "non-echoing reviewer output must independently append partial failure warning: {partial_text}"
        );
        assert!(
            partial_ev_err.as_deref().unwrap_or("").contains("injected diff failure"),
            "review/completed.error must surface partial failure: {partial_ev_err:?}"
        );

        // Deterministic timeout / cancelled / sandbox_failed / sandbox_denied / code==nil / dropped /
        // list error / commit & base underlying git error checks in review.git & runner.
        let runner_errors_ok: bool = eval(
            &h,
            r#"
            local g = require("review.git")
            local orig_run = mare.proc.run
            local orig_list = mare.fs.list
            local real_root = g.repo_root()
            -- 1. timed_out / cancelled / sandbox_failed / sandbox_denied / non-timeout code==nil.
            mare.proc.run = function() return { code = nil, stdout = "", stderr = "", timed_out = true, cancelled = false, dropped = 0 } end
            local d1, e1 = g.run({ "status" })
            assert(d1 == nil and tostring(e1):find("timed out", 1, true), "timed_out error: " .. tostring(e1))

            mare.proc.run = function() return { code = nil, stdout = "", stderr = "", timed_out = false, cancelled = true, dropped = 0 } end
            local dc, ec = g.run({ "status" })
            assert(dc == nil and tostring(ec):find("cancelled", 1, true), "cancelled error: " .. tostring(ec))

            mare.proc.run = function() return { code = nil, stdout = "", stderr = "", timed_out = false, cancelled = false, sandbox_failed = "exec failed", sandbox_marker = "SANDBOX_FAIL: no bwrap", dropped = 0 } end
            local dsf, esf = g.run({ "status" })
            assert(dsf == nil and tostring(esf):find("SANDBOX_FAIL", 1, true), "sandbox_failed error: " .. tostring(esf))

            mare.proc.run = function() return { code = nil, stdout = "", stderr = "", timed_out = false, cancelled = false, sandbox_denied = "read", sandbox_marker = "SANDBOX_DENIED: blocked", dropped = 0 } end
            local dsd, esd = g.run({ "status" })
            assert(dsd == nil and tostring(esd):find("SANDBOX_DENIED", 1, true), "sandbox_denied error: " .. tostring(esd))

            mare.proc.run = function() return { code = nil, signal = 9, stdout = "", stderr = "", timed_out = false, cancelled = false, dropped = 0 } end
            local dsn, esn = g.run({ "status" })
            assert(dsn == nil and tostring(esn):find("signal 9", 1, true), "signal nil-code error: " .. tostring(esn))

            -- 2. rev-parse exit 1 without symbolic-ref must NOT fall back to unborn HEAD.
            mare.proc.run = function(opts)
                if opts.args[1] == "rev-parse" and opts.args[2] == "--show-toplevel" then
                    return { code = 0, stdout = real_root .. "\n", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.args[1] == "rev-parse" then
                    return { code = 1, stdout = "", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.args[1] == "symbolic-ref" then
                    return { code = 1, stdout = "", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                return orig_run(opts)
            end
            local t2, e2 = R:run({ kind = "uncommitted" })
            assert(t2 == nil and e2 ~= nil and not tostring(e2):find("no uncommitted changes", 1, true), "detached/empty exit-1 rev-parse without symbolic-ref must fail: " .. tostring(e2))

            -- 3. commit & base preserve underlying rev-parse / merge-base timeout error.
            mare.proc.run = function(opts)
                if opts.args[1] == "rev-parse" and opts.args[2] == "--show-toplevel" then
                    return { code = 0, stdout = real_root .. "\n", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.args[1] == "rev-parse" or opts.args[1] == "merge-base" then
                    return { code = nil, stdout = "", stderr = "", timed_out = true, cancelled = false, dropped = 0 }
                end
                return orig_run(opts)
            end
            local tc, ec2 = R:run({ kind = "commit", sha = "HEAD" })
            assert(tc == nil and tostring(ec2):find("timed out", 1, true), "commit timeout must surface rather than 'no such commit': " .. tostring(ec2))
            local tb, eb2 = R:run({ kind = "base", branch = "main" })
            assert(tb == nil and tostring(eb2):find("timed out", 1, true), "base timeout must surface rather than 'no merge base': " .. tostring(eb2))

            -- 4. `dropped > 0` from git capture limit propagates into partial failure warning + review/completed.error.
            mare.proc.run = function(opts)
                local res = orig_run(opts)
                if opts.args[3] == "diff" and opts.args[#opts.args] == "HEAD" then
                    res.dropped = 1024
                end
                return res
            end
            local drop_ev_err = nil
            local off_drop = C.cordis:on("review/completed", function(ev) drop_ev_err = ev.error end)
            local td = assert(R:run({ kind = "uncommitted" }))
            off_drop()
            assert(td:find("dropped", 1, true) or td:find("truncated", 1, true), "dropped git output must warn in final output: " .. td)
            assert(drop_ev_err and (drop_ev_err:find("dropped", 1, true) or drop_ev_err:find("truncated", 1, true)), "dropped git output must set review/completed.error: " .. tostring(drop_ev_err))

            -- 5. mare.fs.list failure does NOT fall back to dereferencing mare.fs.stat().
            mare.proc.run = orig_run
            local stat_on_fail = false
            local orig_stat2 = mare.fs.stat
            mare.fs.stat = function(...) stat_on_fail = true; return orig_stat2(...) end
            mare.fs.list = function() return nil, "injected list failure" end
            local ev_list_err = nil
            local off_list = C.cordis:on("review/completed", function(ev) ev_list_err = ev.error end)
            local tl = assert(R:run({ kind = "uncommitted" }))
            off_list()
            mare.fs.list = orig_list
            mare.fs.stat = orig_stat2
            assert(not stat_on_fail, "mare.fs.list failure must not fall back to mare.fs.stat")
            assert(tl:find("injected list failure", 1, true), "list failure must surface: " .. tl)
            assert(ev_list_err and ev_list_err:find("injected list failure", 1, true), "list failure must set review/completed.error: " .. tostring(ev_list_err))

            -- 6. `kind == "other"` non-regular/Windows-like entries are never silently dropped,
            -- and `readlink` spawn errors surface in `failed` rather than aborting `/review`.
            mare.proc.run = function(opts)
                if opts.args[1] == "rev-parse" and opts.args[2] == "--show-toplevel" then
                    return { code = 0, stdout = real_root .. "\n", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.args[1] == "rev-parse" then
                    return { code = 0, stdout = "deadbeef\n", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.args[1] == "ls-files" then
                    return { code = 0, stdout = "win_sym\0", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.cmd == "readlink" then
                    return { code = 1, stdout = "", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                return { code = 0, stdout = "", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
            end
            mare.fs.list = function() return { { name = "win_sym", kind = "other" } } end
            local tother, eother = R:run({ kind = "uncommitted" })
            assert(
                tother == nil and eother ~= nil and not tostring(eother):find("no uncommitted changes", 1, true) and tostring(eother):find("win_sym", 1, true),
                "kind == other entry must surface failure instead of silent empty diff: t=" .. tostring(tother) .. " e=" .. tostring(eother)
            )

            -- Simulate Windows `kind == "other"` symlink: fallback diff succeeds when `u ~= ""`
            -- and fails loudly when `u == ""`.
            local orig_os = mare.os
            mare.os = "windows"
            mare.proc.run = function(opts)
                if opts.args[1] == "rev-parse" and opts.args[2] == "--show-toplevel" then
                    return { code = 0, stdout = real_root .. "\n", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.args[1] == "rev-parse" then
                    return { code = 0, stdout = "deadbeef\n", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.args[1] == "ls-files" then
                    return { code = 0, stdout = "win_sym\0", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.args[3] == "diff" and opts.args[8] == "--no-index" then
                    return { code = 1, stdout = "diff --git a/win_sym b/win_sym\nnew file mode 120000\n--- /dev/null\n+++ b/win_sym\n@@ -0,0 +1 @@\n+target.txt\n", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                return { code = 0, stdout = "", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
            end
            local twin_ok, ewin_ok = R:run({ kind = "uncommitted" })
            assert(twin_ok and twin_ok:find("b/win_sym", 1, true), "Windows kind == other fallback diff must succeed: " .. tostring(ewin_ok))

            mare.proc.run = function(opts)
                if opts.args[1] == "rev-parse" and opts.args[2] == "--show-toplevel" then
                    return { code = 0, stdout = real_root .. "\n", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.args[1] == "rev-parse" then
                    return { code = 0, stdout = "deadbeef\n", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.args[1] == "ls-files" then
                    return { code = 0, stdout = "win_sym\0", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.args[3] == "diff" and opts.args[8] == "--no-index" then
                    return { code = 0, stdout = "", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                return { code = 0, stdout = "", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
            end
            local twin_empty, ewin_empty = R:run({ kind = "uncommitted" })
            mare.os = orig_os
            assert(
                twin_empty == nil and ewin_empty ~= nil and tostring(ewin_empty):find("win_sym", 1, true),
                "Windows kind == other with empty diff must fail loudly: t=" .. tostring(twin_empty) .. " e=" .. tostring(ewin_empty)
            )

            -- `readlink` spawn error (e.g. ENOENT) is captured into `failed`/`partial_error` cleanly.
            -- Simulate POSIX so Windows hosts still exercise `probe_symlink`'s `readlink` branch.
            mare.os = "linux"
            mare.fs.list = function()
                return { { name = "ext.txt", kind = "other" }, { name = "local.txt", kind = "other" } }
            end
            mare.proc.run = function(opts)
                if opts.cmd == "readlink" then
                    error("spawn ENOENT")
                end
                return orig_run(opts)
            end
            local ev_rl_err = nil
            local off_rl = C.cordis:on("review/completed", function(ev) ev_rl_err = ev.error end)
            local t_rl, e_rl = R:run({ kind = "uncommitted" })
            off_rl()
            mare.os = orig_os
            mare.fs.list = orig_list
            mare.proc.run = orig_run
            assert(
                t_rl ~= nil and e_rl == nil and t_rl:find("Warning: failed to diff untracked files", 1, true) and t_rl:find("spawn ENOENT", 1, true),
                "readlink spawn error must be captured cleanly into partial warning: t=" .. tostring(t_rl) .. " e=" .. tostring(e_rl)
            )
            assert(
                ev_rl_err and ev_rl_err:find("spawn ENOENT", 1, true),
                "review/completed.error must surface readlink spawn error: " .. tostring(ev_rl_err)
            )

            -- 7. `ls-files -z` with `dropped > 0` warns about incomplete untracked enumeration
            -- without parsing cut omission fragments as filenames.
            mare.proc.run = function(opts)
                if opts.args[1] == "ls-files" then
                    return { code = 0, stdout = "cut_a\n...[100 bytes omitted]...\ncut_b\0", stderr = "", timed_out = false, cancelled = false, dropped = 100 }
                end
                return orig_run(opts)
            end
            local ev_ls_drop = nil
            local off_ls_drop = C.cordis:on("review/completed", function(ev) ev_ls_drop = ev.error end)
            local tls_drop = assert(R:run({ kind = "uncommitted" }))
            off_ls_drop()
            mare.proc.run = orig_run
            assert(
                not tls_drop:find("cut_a", 1, true) and not tls_drop:find("cut_b", 1, true),
                "truncated ls-files -z fragments must not be parsed as failed file paths: " .. tls_drop
            )
            assert(
                tls_drop:find("untracked", 1, true) and tls_drop:find("100 bytes dropped", 1, true),
                "truncated ls-files -z must warn about incomplete untracked enumeration: " .. tls_drop
            )
            assert(ev_ls_drop and ev_ls_drop:find("100 bytes dropped", 1, true), "review/completed.error must surface ls-files dropped bytes: " .. tostring(ev_ls_drop))

            -- 8. `symbolic-ref` returning a branch whose ref actually exists in `show-ref --verify --quiet`
            -- (`code == 0` with empty stdout in real git) must fail rather than misclassifying as unborn HEAD.
            mare.proc.run = function(opts)
                if opts.args[1] == "rev-parse" and opts.args[2] == "--show-toplevel" then
                    return { code = 0, stdout = real_root .. "\n", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.args[1] == "rev-parse" then
                    return { code = 1, stdout = "", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.args[1] == "symbolic-ref" then
                    return { code = 0, stdout = "refs/heads/main\n", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                if opts.args[1] == "show-ref" then
                    return { code = 0, stdout = "", stderr = "", timed_out = false, cancelled = false, dropped = 0 }
                end
                return orig_run(opts)
            end
            local tref, eref = R:run({ kind = "uncommitted" })
            mare.proc.run = orig_run
            assert(
                tref == nil and eref ~= nil and not tostring(eref):find("no uncommitted changes", 1, true),
                "broken existing branch ref must not be misclassified as unborn HEAD: " .. tostring(eref)
            )
            return true
            "#,
        )
        .await;
        assert!(runner_errors_ok);

        // Remove real changes so only the nested git repo remains: must report no uncommitted changes
        // cleanly without running `git diff --no-index` on the nested repo directory.
        std::fs::remove_file(outside.join("ext.txt")).unwrap();
        std::fs::remove_file(sub.join("local.txt")).unwrap();
        git(&repo, &["checkout", "--", "root.txt"]);
        let err: String = eval(&h, r#"local _, e = R:run({ kind = "uncommitted" }) return e"#).await;
        assert!(err.contains("no uncommitted changes"), "nested repo alone must be skipped: {err}");

        h.shutdown().await;
        drop(env);

        // 2. Linked git worktree (`git worktree add`) started from a subdirectory inside the worktree.
        let mut wt_env = TestEnv::new().await;
        let main_repo = wt_env.cwd.join("main-repo");
        let linked_wt = wt_env.cwd.join("linked-wt");
        std::fs::create_dir_all(main_repo.join("sub")).unwrap();
        git(&main_repo, &["init", "-q"]);
        std::fs::write(main_repo.join("root.txt"), "base\n").unwrap();
        std::fs::write(main_repo.join("sub/s.txt"), "sub\n").unwrap();
        git(&main_repo, &["add", "."]);
        git(&main_repo, &["commit", "-qm", "init"]);
        git(&main_repo, &["worktree", "add", "-q", "-b", "wt-branch", linked_wt.to_str().unwrap()]);
        std::fs::write(linked_wt.join("wt-external.txt"), "wt untracked\n").unwrap();

        wt_env.cwd = linked_wt.join("sub");
        let h_wt = wt_env
            .host()
            .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"])
            .faux(json!([]))
            .build()
            .await;
        expose(&h_wt);
        global(&h_wt, "R", h_wt.service_table("review").unwrap());
        let (wt_text, wt_err): (Option<String>, Option<String>) =
            eval(&h_wt, r#"local t, e = R:run({ kind = "uncommitted" }) return t, e"#).await;
        let wt_text = wt_text.unwrap_or_else(|| panic!("worktree review failed: {wt_err:?}"));
        assert!(
            wt_text.contains("b/wt-external.txt") && wt_text.contains("+wt untracked"),
            "linked worktree external untracked file must be included from subdir: {wt_text}"
        );
        h_wt.shutdown().await;
        drop(wt_env);

        // 3. Unborn HEAD repository (no commits yet): staged, unstaged, and untracked changes work.
        let mut unborn_env = TestEnv::new().await;
        let u_repo = unborn_env.cwd.join("unborn-repo");
        std::fs::create_dir_all(u_repo.join("sub")).unwrap();
        git(&u_repo, &["init", "-q"]);
        std::fs::write(u_repo.join("staged.txt"), "staged-content\n").unwrap();
        std::fs::write(u_repo.join("unstaged.txt"), "index-v1\n").unwrap();
        git(&u_repo, &["add", "staged.txt", "unstaged.txt"]);
        std::fs::write(u_repo.join("unstaged.txt"), "worktree-v2\n").unwrap();
        std::fs::write(u_repo.join("untracked.txt"), "unborn-untracked\n").unwrap();
        // A real untracked file literally named `_err` must diff alongside normal files.
        std::fs::write(u_repo.join("_err"), "literal _err file\n").unwrap();

        unborn_env.cwd = u_repo.join("sub");
        let h_u = unborn_env
            .host()
            .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"])
            .faux(json!([]))
            .build()
            .await;
        expose(&h_u);
        global(&h_u, "R", h_u.service_table("review").unwrap());
        let (u_text, u_err): (Option<String>, Option<String>) =
            eval(&h_u, r#"local t, e = R:run({ kind = "uncommitted" }) return t, e"#).await;
        let u_text = u_text.unwrap_or_else(|| panic!("unborn HEAD review failed: {u_err:?}"));
        assert!(
            u_text.contains("staged.txt")
                && u_text.contains("+staged-content")
                && u_text.contains("unstaged.txt")
                && u_text.contains("+worktree-v2")
                && u_text.contains("b/_err")
                && u_text.contains("b/untracked.txt"),
            "unborn HEAD repo must include staged, unstaged, _err, and untracked changes: {u_text}"
        );
        h_u.shutdown().await;
        drop(unborn_env);

        // 4. Non-git directory must surface real git diagnostic rather than "no uncommitted changes".
        let non_git_env = TestEnv::new().await;
        let h2 = non_git_env
            .host()
            .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"])
            .faux(json!([]))
            .build()
            .await;
        expose(&h2);
        global(&h2, "R", h2.service_table("review").unwrap());
        let err: String = eval(&h2, r#"local _, e = R:run({ kind = "uncommitted" }) return e"#).await;
        let err_lower = err.to_lowercase();
        assert!(
            !err.contains("no uncommitted changes") && err_lower.contains("not a git repository"),
            "non-git failure must surface git diagnostic: {err}"
        );
        h2.shutdown().await;
        drop(non_git_env);

        // 5. Symlink whose own target path exceeds `untracked_file_bytes` is skipped cleanly,
        // distinct from `big_target_link` (a short symlink pointing to a large target file).
        #[cfg(unix)]
        {
            let mut link_limit_env = TestEnv::new().await;
            let l_repo = link_limit_env.cwd.join("link-limit-repo");
            std::fs::create_dir_all(&l_repo).unwrap();
            git(&l_repo, &["init", "-q"]);
            std::fs::write(l_repo.join("base.txt"), "base\n").unwrap();
            git(&l_repo, &["add", "."]);
            git(&l_repo, &["commit", "-qm", "init"]);
            std::os::unix::fs::symlink("base.txt", l_repo.join("short_link")).unwrap();
            std::os::unix::fs::symlink("very_long_symlink_target_name", l_repo.join("long_target_link")).unwrap();
            link_limit_env.cwd = l_repo;
            let h_lim = link_limit_env
                .host()
                .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"])
                .faux(json!([]))
                .config(json!({ "plugins": { "review": { "untracked_file_bytes": 12 } } }))
                .build()
                .await;
            expose(&h_lim);
            global(&h_lim, "R", h_lim.service_table("review").unwrap());
            let (lim_text, lim_err): (Option<String>, Option<String>) =
                eval(&h_lim, r#"local t, e = R:run({ kind = "uncommitted" }) return t, e"#).await;
            let lim_text = lim_text.unwrap_or_else(|| panic!("link limit review failed: {lim_err:?}"));
            assert!(
                lim_text.contains("b/short_link") && !lim_text.contains("b/long_target_link"),
                "symlink with target > untracked_file_bytes must be skipped while short symlink is diffed: {lim_text}"
            );
            assert!(
                lim_text.contains("long_target_link"),
                "skipped oversize symlink path must be noted: {lim_text}"
            );
            h_lim.shutdown().await;
        }
    })
    .await
}

/// changes:diffs() gives each turn its own change (before → the next turn's backup), not the
/// file's state now.
#[tokio::test]
async fn per_turn_diffs_show_each_turns_own_change() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "v1\n").unwrap();
        let h = env
            .host()
            .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"])
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "CH", h.service_table("changes").unwrap());
        let call = |id: &str, name: &str, args: Value| {
            mare_shared::lua::json_to_lua(h.lua(), &json!({ "id": id, "name": name, "arguments": args })).unwrap()
        };
        exec(&h, r#"mare.snapshot.begin_turn("t1")"#).await;
        global(&h, "R", call("r", "read", json!({ "path": "a.txt" })));
        exec(&h, "T:execute(R, {})").await;
        global(&h, "W", call("w1", "write", json!({ "path": "a.txt", "content": "v2\n" })));
        exec(&h, "T:execute(W, {})").await;
        exec(&h, r#"mare.snapshot.begin_turn("t2")"#).await;
        global(&h, "W", call("w2", "write", json!({ "path": "a.txt", "content": "v3\n" })));
        exec(&h, "T:execute(W, {})").await;
        let (o1, n1, o2, n2): (String, String, String, String) = eval(
            &h,
            r#"local d = CH:diffs()
               return d[1].files[1].old, d[1].files[1].new, d[2].files[1].old, d[2].files[1].new"#,
        )
        .await;
        assert_eq!((o1.as_str(), n1.as_str()), ("v1\n", "v2\n"), "turn 1: its own change");
        assert_eq!((o2.as_str(), n2.as_str()), ("v2\n", "v3\n"), "turn 2");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn memory_add_appends_to_the_project_agents_md() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join(".git/objects")).unwrap();
        std::fs::create_dir_all(env.cwd.join(".git/refs")).unwrap();
        std::fs::write(env.cwd.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(env.cwd.join("AGENTS.md"), "# Rules\n- old").unwrap();
        let h = env
            .host()
            .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"])
            .faux(json!([]))
            .no_session()
            .build()
            .await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"CM:run("/memory add   use tabs \n")"#).await;
        wait_until(WAIT_SECS, "the note to be written", || async {
            std::fs::read_to_string(env.cwd.join("AGENTS.md")).unwrap().contains("- use tabs")
        })
        .await;
        // the notice follows the write: under load it can land a moment later
        wait_until(WAIT_SECS, "the next-session notice", || async { notices(&h).await.contains("next session") }).await;
        assert_eq!(std::fs::read_to_string(env.cwd.join("AGENTS.md")).unwrap(), "# Rules\n- old\n- use tabs\n");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cfg_root_config_command_has_project_tab_and_ignored_markers() {
    local(async {
        let env = TestEnv::new().await;
        let repo = dunce::canonicalize(&env.cwd).unwrap();
        let sub = repo.join("sub");
        let dir = sub.join("dir");
        std::fs::create_dir_all(repo.join(".git/objects")).unwrap();
        std::fs::create_dir_all(repo.join(".git/refs")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(repo.join(".mare")).unwrap();
        std::fs::create_dir_all(&dir).unwrap();

        let run_config = |cwd: &std::path::Path| {
            let mut b = env.host().faux(json!([])).no_session();
            b.opts.cwd = cwd.to_path_buf();
            async move {
                let h = b.build().await;
                expose(&h);
                fake_ui(&h).await;
                global(&h, "CM", h.service_table("commands").unwrap());
                exec(
                    &h,
                    r#"SEL = nil
                       mare.ui.select = function(o) SEL = o return nil end
                       CM:run("/config")"#,
                )
                .await;
                wait_until(WAIT_SECS, "/config select opened", || {
                    let h = h.clone();
                    async move { eval::<bool>(&h, "return SEL ~= nil").await }
                })
                .await;
                let tabs_json: String = eval(&h, "return mare.json.encode(SEL.tabs)").await;
                h.shutdown().await;
                let tabs: Value = serde_json::from_str(&tabs_json).unwrap();
                tabs
            }
        };

        // (a) Fixture with repo/.mare only -> resource root = repo, detail names started in dir, no ignored item.
        let tabs_a = run_config(&dir).await;
        let proj_a = tabs_a
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "Project")
            .expect("Project tab missing in case (a)");
        let items_a = proj_a["items"].as_array().unwrap();
        let root_a = items_a.iter().find(|it| it["label"] == "resource root").expect("resource root item missing");
        let detail_a = root_a["detail"].as_str().unwrap();
        assert!(
            detail_a.contains(&repo.display().to_string()) && detail_a.contains("started in"),
            "unexpected detail_a: {detail_a}"
        );
        assert!(items_a.iter().all(|it| it["label"] != "ignored"), "no ignored expected: {items_a:?}");

        // (b) Add repo/sub/.mcp.json -> resource root = repo/sub, ignored item names repo.
        std::fs::write(sub.join(".mcp.json"), "{}").unwrap();
        let tabs_b = run_config(&dir).await;
        let proj_b = tabs_b
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "Project")
            .expect("Project tab missing in case (b)");
        let items_b = proj_b["items"].as_array().unwrap();
        let root_b = items_b.iter().find(|it| it["label"] == "resource root").expect("resource root item missing");
        assert!(root_b["detail"].as_str().unwrap().contains(&sub.display().to_string()), "{root_b}");
        let ign_b = items_b.iter().find(|it| it["label"] == "ignored").expect("ignored item missing");
        assert!(ign_b["detail"].as_str().unwrap().contains(&repo.display().to_string()), "{ign_b}");
    })
    .await
}

/// commands domain: a command receives what
/// was submitted with its line — the arguments as the first text block, then the images — as
/// `run(args, input)`; an alias hands it on. Reference: the plugin repository's `/goal`
/// (`plugins/goal/lua/goal/input.lua`) and `/plan` (`plugins/plan-mode/init.lua:214`) read
/// `input.content` this way.
#[tokio::test]
async fn a_command_receives_the_submitted_content() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            "CM:register('probe', { run = function(args, input) mare.g.probe = mare.json.encode({ args, input }) end })
             CM:register('pr', { alias_of = 'probe' })",
        )
        .await;
        let image = json!({ "type": "image", "data": "aGk=", "mime": "image/png" });
        for line in ["/probe look here", "/pr look here"] {
            h.submit_with(line, vec![image.clone()]).await;
            let got: String = eval(&h, "return mare.g.probe").await;
            let got: Value = serde_json::from_str(&got).unwrap();
            assert_eq!(got[0], "look here", "{line}");
            assert_eq!(got[1]["content"], json!([{ "type": "text", "text": "look here" }, image]), "{line}");
        }
        h.shutdown().await;
    })
    .await
}

/// commands domain: a command's `complete(prefix)` answers Tab on
/// its argument — `/model gpt` offers the matching models (the definition existed, nothing called
/// it). A failing `complete` offers nothing instead of breaking completion.
#[tokio::test]
async fn a_command_completes_its_own_arguments() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            "CM:register('probe', { args = '[name]', run = function() end,
               complete = function(prefix) return { { label = prefix .. '-one', insert = prefix .. '-one' } } end })
             CM:register('broken', { run = function() end, complete = function() error('boom') end })",
        )
        .await;
        let menu = h
            .bail_json("input/complete", json!({ "token": "ab", "start": 7, "line_index": 0, "text": "/probe ab" }))
            .await;
        assert_eq!(menu.unwrap_or_default()[0]["label"], "ab-one");
        let broken = h
            .bail_json("input/complete", json!({ "token": "x", "start": 8, "line_index": 0, "text": "/broken x" }))
            .await;
        assert!(broken.is_none_or(|m| m.as_array().is_none_or(|a| a.is_empty())), "nothing offered");
        h.shutdown().await;
    })
    .await
}

/// commands domain: `running` lets a command run
/// only during a turn, `tui` only in the terminal UI — refused with the reason otherwise — and
/// `/init` declares `idle` while `/compact` stays available to queue during a turn.
#[tokio::test]
async fn running_and_tui_availability_are_declared_not_hand_written() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([{ "text": "slow answer ".repeat(100), "delay_ms": 40 }]))
            .build()
            .await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"GOT = {}
               CM:register("during", { availability = "running", run = function() GOT[#GOT + 1] = "during" end })
               CM:register("termonly", { availability = "tui", run = function() GOT[#GOT + 1] = "tui" end })"#,
        )
        .await;
        let idle: String =
            eval(&h, r#"local ok, r = pcall(CM.run, CM, "/during") assert(not ok) return tostring(r.message)"#).await;
        assert!(idle.contains("isn't available when no turn is running"), "{idle}");
        let headless: String =
            eval(&h, r#"local ok, r = pcall(CM.run, CM, "/termonly") assert(not ok) return tostring(r.message)"#).await;
        assert!(headless.contains("isn't available outside the terminal UI"), "{headless}");
        exec(&h, r#"mare.task.spawn(function() A:prompt("hi") end)"#).await;
        wait_until(WAIT_SECS, "the turn to start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return A:get().busy").await }
        })
        .await;
        exec(&h, r#"CM:run("/during")"#).await;
        let busy_init: String =
            eval(&h, r#"local ok, r = pcall(CM.run, CM, "/init") assert(not ok) return tostring(r.message)"#).await;
        assert!(busy_init.contains("/init isn't available while a turn is running"), "{busy_init}");
        let busy_compact: String =
            eval(&h, r#"local r = CM:run("/compact") return r and r.result and r.result.status or """#).await;
        assert_eq!(busy_compact, "queued", "/compact queues during a turn instead of refusing");
        assert_eq!(eval::<String>(&h, "return table.concat(GOT, ',')").await, "during");
        h.shutdown().await;
    })
    .await
}

/// commands contract: `commands:run` waits out an in-flight `/reload` (`reload_barrier`) and
/// fails closed when the VM's durable session barrier is poisoned (`exec_gate`).
#[tokio::test]
async fn commands_run_enforces_exec_gate_and_reload_barrier() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir().join("plugins")).unwrap();
        let gate_dir = env.cwd.join("reload-gate");
        std::fs::create_dir_all(&gate_dir).unwrap();
        std::fs::write(
            env.config_dir().join("plugins/reload_gate.lua"),
            format!(
                r#"return {{ name = "reload-gate", apply = function(ctx)
  ctx:effect(function() return function()
    local gate = {:?}
    local f = assert(io.open(gate .. "/started", "w")); f:close()
    for _ = 1, 3000 do
      if mare.fs.exists(gate .. "/release") then return end
      mare.task.sleep(10)
    end
    error("reload gate timed out")
  end end)
end }}"#,
                gate_dir
            ),
        )
        .unwrap();
        let h = env.host().faux(json!([])).no_session().user_plugins().build().await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"RAN = 0; CM:register("probe", { run = function() RAN = RAN + 1 end })"#).await;

        let reloading = {
            let h = h.clone();
            tokio::task::spawn_local(async move { h.kernel.reload(Some("reload-gate")).await.unwrap() })
        };
        wait_until(WAIT_SECS, "reload cleanup to enter", || async { gate_dir.join("started").exists() }).await;

        let running = {
            let h = h.clone();
            tokio::task::spawn_local(async move {
                exec(&h, r#"CM:run("/probe")"#).await;
            })
        };
        tokio::task::yield_now().await;
        assert_eq!(eval::<i64>(&h, "return RAN").await, 0, "commands.run must wait behind reload_barrier");

        std::fs::write(gate_dir.join("release"), "ok").unwrap();
        reloading.await.unwrap();
        running.await.unwrap();
        assert_eq!(eval::<i64>(&h, "return RAN").await, 1);

        mare_binding::exec_gate::poison(h.lua(), "test-poison");
        let err: String =
            eval(&h, r#"local ok, e = pcall(CM.run, CM, "/probe") assert(not ok) return tostring(e)"#).await;
        assert!(err.contains("session transaction failed: test-poison"), "{err}");
        assert_eq!(eval::<i64>(&h, "return RAN").await, 1, "poisoned VM refuses commands.run");
        h.shutdown().await;
    })
    .await
}

/// Review regressions:
/// 1. TUI `/commands` `browse()` uses `run_local` so `/lua` (`local_only`) works and unavailable
///    commands only emit a warning without raising a second red error bar;
/// 2. Double-`Esc` (`/undo` in `--no-session`), `/skills` picking a failing skill, and `<M-p>`
///    on `/model` failure never escape `key/interrupt` / `ctx:spawn` into kernel `problems`.
#[tokio::test]
async fn tui_browse_double_esc_skills_and_model_key_isolate_command_errors() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir().join("skills/badskill")).unwrap();
        std::fs::write(
            env.config_dir().join("skills/badskill/SKILL.md"),
            "---\nname: badskill\ndescription: broken skill\n---\nbody\n",
        )
        .unwrap();
        let mut b = env.host().faux(json!([])).no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = b.build().await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"mare.ui.connected = function() return true end"#).await;
        h.kernel.reload(Some("ui")).await.unwrap();
        exec(
            &h,
            r#"
            N = {}
            mare.ui.notify = function(t, lvl) N[#N + 1] = (lvl or "info") .. ":" .. tostring(t) end
            mare.ui.overlay = function() end
            local picked
            mare.ui.select = function(opts)
              for i, item in ipairs(opts.items or {}) do
                if item.label == picked then return i end
              end
              return nil
            end
            CM:register("lua", { local_only = true, run = function() LUA_BROWSED = true end })
            CM:register("skill:badskill", { run = function() error("skill-boom") end })
            _G.set_pick = function(l) picked = l end
            "#,
        )
        .await;

        // 1. Double-Esc -> `/undo` fails in `--no-session` cleanly with warning, zero problems.
        h.kernel.emit_json("key/interrupt", json!({ "editor_empty": true })).await;
        h.kernel.emit_json("key/interrupt", json!({ "editor_empty": true })).await;
        assert!(h.kernel.problems().is_empty(), "double-Esc leaked into problems: {:?}", h.kernel.problems());
        assert!(notices(&h).await.contains("without a saved session"), "{}", notices(&h).await);

        // 2. `/commands` browse picks `/lua` (succeeds) and `/resume` (warns, no red error bar).
        exec(
            &h,
            r#"
            N = {}
            set_pick("/lua")
            C.cordis:get("commands"):run("/commands")
            set_pick("/resume")
            C.cordis:get("commands"):run("/commands")
            "#,
        )
        .await;
        assert!(eval::<bool>(&h, "return LUA_BROWSED == true").await);
        let n = notices(&h).await;
        assert!(!n.contains("error:"), "browse emitted unexpected error notice: {n}");
        assert!(h.kernel.problems().is_empty(), "browse leaked into problems: {:?}", h.kernel.problems());

        // 3. `/skills` selecting a failing skill does not pollute problems.
        exec(
            &h,
            r#"
            set_pick("/skill:badskill")
            C.cordis:get("commands"):run("/skills")
            "#,
        )
        .await;
        assert!(h.kernel.problems().is_empty(), "/skills leaked into problems: {:?}", h.kernel.problems());
        h.shutdown().await;
    })
    .await
}

/// mare-plugins#168: `run_local` must not emit a duplicate warning `ui.notify` when a rejected
/// command already emitted the exact same warning message during `run()`, while still emitting
/// the warning when the command did NOT already notify (or notified with a different message).
#[tokio::test]
async fn run_local_deduplicates_identical_warning_notify_on_rejected_command() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env.host().faux(json!([])).no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = b.build().await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"mare.ui.connected = function() return true end"#).await;
        h.kernel.reload(Some("ui")).await.unwrap();
        exec(
            &h,
            r#"
            N = {}
            mare.ui.notify = function(t, lvl) N[#N + 1] = (lvl or "info") .. ":" .. tostring(t) end
            local picked
            mare.ui.select = function(opts)
              for i, item in ipairs(opts.items or {}) do
                if item.label == picked then return i end
              end
              return nil
            end
            _G.set_pick = function(l) picked = l end

            CM:register("pre-notified", {
              run = function()
                ui.notify("already warned", "warning")
                return { status = "rejected", reason = "already warned" }
              end,
            })
            CM:register("unnotified", {
              run = function()
                return { status = "rejected", reason = "only returned" }
              end,
            })
            CM:register("other-warn", {
              run = function()
                ui.notify("side note", "warning")
                return { status = "rejected", reason = "rejection reason" }
              end,
            })
            "#,
        )
        .await;

        // 1. Pre-notified plugin rejection: warning must appear once, not twice.
        exec(&h, r#"N = {}; set_pick("/pre-notified"); C.cordis:get("commands"):run("/commands")"#).await;
        let n1 = notices(&h).await;
        assert_eq!(n1, "warning:already warned", "duplicate warning must be deduplicated, got: {n1}");

        // 2. Un-notified plugin rejection: run_local must still emit the warning once.
        exec(&h, r#"N = {}; set_pick("/unnotified"); C.cordis:get("commands"):run("/commands")"#).await;
        let n2 = notices(&h).await;
        assert_eq!(n2, "warning:only returned", "unnotified rejection must still warn: {n2}");

        // 3. Different warning inside run() + different rejection reason: both must appear.
        exec(&h, r#"N = {}; set_pick("/other-warn"); C.cordis:get("commands"):run("/commands")"#).await;
        let n3 = notices(&h).await;
        assert_eq!(
            n3, "warning:side note\nwarning:rejection reason",
            "distinct warning and rejection reason must both appear: {n3}"
        );

        // 4. Core built-in rejection (/resume in --no-session): must still warn once.
        exec(&h, r#"N = {}; set_pick("/resume"); C.cordis:get("commands"):run("/commands")"#).await;
        let n4 = notices(&h).await;
        assert_eq!(
            n4, "warning:/resume isn't available without a saved session (--no-session)",
            "core built-in rejection must still warn once: {n4}"
        );

        h.shutdown().await;
    })
    .await
}

/// Alias argument completion (`/effort <Tab>`) and unavailable completion hints (`(after this
/// turn)` / `(unavailable here)` with `MareDim`); plus in-process `/q` and `/status` exemption
/// when `exec_gate` is poisoned; plus `/doctor` warning redaction & quiet non-UI RPC mode.
#[tokio::test]
async fn alias_completion_hints_status_exemption_and_doctor_redaction() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).no_session().build().await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());
        global(&h, "A", h.service_table("agent").unwrap());

        // Alias argument completion: `/effort ` delegates to `thinking`'s complete(prefix).
        exec(
            &h,
            r#"
            CM:register("probe-target", {
              args = "[x]",
              complete = function(p) return { { label = p .. "-via-alias", insert = p .. "-via-alias" } } end,
              run = function() end,
            })
            CM:register("pa", { alias_of = "probe-target" })
            "#,
        )
        .await;
        let alias_comp = h
            .bail_json("input/complete", json!({ "token": "hi", "start": 4, "line_index": 0, "text": "/pa hi" }))
            .await
            .expect("alias completion");
        assert_eq!(alias_comp[0]["label"], "hi-via-alias");

        // Unavailable completion detail for `/resume` under `--no-session`.
        let cmd_menu_raw: String = eval(
            &h,
            r#"return mare.json.encode(mare.ui.completion.collect({ token = "/res", start = 0, line_index = 0, force = true }))"#,
        )
        .await;
        let cmd_menu: Value = serde_json::from_str(&cmd_menu_raw).unwrap();
        let resume = cmd_menu.as_array().unwrap().iter().find(|i| i["label"] == "/resume").expect("/resume item");
        assert_eq!(resume["style"], "MareDim", "{resume}");
        assert!(resume["detail"].as_str().unwrap_or("").contains("(unavailable here)"), "{resume}");

        // `/init` while busy shows `(after this turn)`; `/compact` stays available to queue.
        exec(&h, r#"A.activity = function() return { version = 1, busy = true, queued = 0, turn_cancelled = false } end"#).await;
        let busy_menu_raw: String = eval(
            &h,
            r#"return mare.json.encode(mare.ui.completion.collect({ token = "/in", start = 0, line_index = 0, force = true }))"#,
        )
        .await;
        let busy_menu: Value = serde_json::from_str(&busy_menu_raw).unwrap();
        let init = busy_menu.as_array().unwrap().iter().find(|i| i["label"] == "/init").expect("/init item");
        assert_eq!(init["style"], "MareDim", "{init}");
        assert!(init["detail"].as_str().unwrap_or("").contains("(after this turn)"), "{init}");
        let compact_menu_raw: String = eval(
            &h,
            r#"return mare.json.encode(mare.ui.completion.collect({ token = "/com", start = 0, line_index = 0, force = true }))"#,
        )
        .await;
        let compact_menu: Value = serde_json::from_str(&compact_menu_raw).unwrap();
        let compact = compact_menu.as_array().unwrap().iter().find(|i| i["label"] == "/compact").expect("/compact item");
        assert_eq!(compact["style"], "MareAccent", "{compact}");
        assert_eq!(compact["hint"], "[focus|--cancel]", "{compact}");

        // /doctor redacts config_warnings and suppresses stdout print in non-print/non-tui mode.
        let doctor_ok: bool = eval(
            &h,
            r#"
            mare.config_warnings = function() return { "bad api_key = sk-super-secret-value-123456" } end
            local checks = require("commands.doctor")(C.cordis)
            for _, c in ipairs(checks) do
              if c.name == "config" then
                assert(not c.detail:find("sk-super-secret-value-123456", 1, true), "unredacted config warning: " .. c.detail)
                return true
              end
            end
            return false
            "#,
        )
        .await;
        assert!(doctor_ok);

        // In-process Lua `/status` and `/q` remain exempt under exec_gate::poison.
        mare_binding::exec_gate::poison(h.lua(), "test-poison");
        exec(
            &h,
            r#"
            mare.ui.connected = function() return false end
            CM:run("/status")
            mare.ui.exit = function() QUIT_CALLED = true end
            CM:run("/q")
            assert(QUIT_CALLED == true, "/q must run under exec_gate")
            "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn review_enforces_read_only_and_blocks_file_writes() {
    local(async {
        let env = TestEnv::new().await;
        git(&env.cwd, &["init", "-q"]);
        std::fs::write(env.cwd.join("tracked.txt"), "v1\n").unwrap();
        git(&env.cwd, &["add", "."]);
        git(&env.cwd, &["commit", "-qm", "init"]);
        std::fs::write(env.cwd.join("tracked.txt"), "v2\n").unwrap();

        // Script the reviewer subagent to attempt both `write` (not in read-only tools) and
        // a mutating `bash` command (denied under read-only preset/sandbox).
        let script = json!([
            { "tool_calls": [
                { "name": "write", "arguments": { "path": "review-write.txt", "content": "nope\n" } },
                { "name": "bash", "arguments": { "command": "echo nope > review-bash.txt" } }
            ] },
            { "text": "review complete" }
        ]);
        let h = env
            .host()
            .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"])
            .faux(script)
            .build()
            .await;
        expose(&h);
        global(&h, "R", h.service_table("review").unwrap());
        let text: String = eval(&h, r#"return R:run({ kind = "uncommitted" })"#).await;
        assert!(text.contains("review complete"), "{text}");
        assert!(!env.cwd.join("review-write.txt").exists(), "/review must not allow write tool");
        assert!(!env.cwd.join("review-bash.txt").exists(), "/review must not allow mutating bash");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn clear_starts_fresh_session_and_session_id_reports_current_id() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["changes", "review", "status", "usage", "compact", "copy", "file-ref"])
            .faux(json!([{ "text": "hello back" }]))
            .build()
            .await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());
        h.prompt("hello", json!({})).await.unwrap();
        let before_id: String = eval(&h, "return S:info().session_id").await;
        let before_msgs: usize = eval(&h, "return #A:list_messages().data").await;
        assert!(before_msgs >= 2, "expected messages before /clear");

        let (noted, after_id, after_msgs): (String, String, usize) = eval(
            &h,
            r#"
            local notes = {}
            mare.ui.notify = function(msg) notes[#notes + 1] = tostring(msg) end
            CM:run("/session id")
            CM:run("/clear")
            return table.concat(notes, "\n"), S:info().session_id, #A:list_messages().data
            "#,
        )
        .await;
        assert!(noted.contains(&before_id), "/session id must notify current id {before_id}: {noted}");
        assert_ne!(after_id, before_id, "/clear must switch to a fresh session id");
        assert_eq!(after_msgs, 0, "/clear must clear conversation history");
        h.shutdown().await;
    })
    .await
}

/// `/init` is registered with `availability =
/// "idle"` and submits the AGENTS.md initialization prompt via `input/submit`.
#[tokio::test]
async fn init_command_submits_agents_md_prompt_and_is_idle_only() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&[]).no_session().build().await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());
        let (avail, submitted): (String, String) = eval(
            &h,
            r#"local def = assert(CM:get("init"))
               local got = ""
               C.cordis:on("input/submit", function(ev) got = tostring(ev.text or "") end)
               CM:run("/init")
               local deadline = mare.task.clock() + 2000
               while got == "" and mare.task.clock() < deadline do mare.task.sleep(10) end
               return tostring(def.availability), got"#,
        )
        .await;
        assert_eq!(avail, "idle");
        assert!(
            submitted.contains("AGENTS.md") && submitted.contains("build, lint and test commands"),
            "unexpected /init prompt: {submitted}"
        );
        h.shutdown().await;
    })
    .await
}

/// `/profile` warns (without failing startup) when a third-party plugin yields during `apply`.
#[tokio::test]
async fn profile_warns_when_third_party_plugin_apply_yields() {
    local(async {
        let env = TestEnv::new().await;
        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(plugins_dir.join("slow-user")).unwrap();
        std::fs::create_dir_all(plugins_dir.join("fast-user")).unwrap();
        std::fs::write(
            plugins_dir.join("slow-user/init.lua"),
            r#"return {
                name = "slow-user",
                apply = function()
                    mare.task.sleep(1)
                end,
            }"#,
        )
        .unwrap();
        std::fs::write(
            plugins_dir.join("fast-user/init.lua"),
            r#"return {
                name = "fast-user",
                apply = function() end,
            }"#,
        )
        .unwrap();

        let h = env.host().builtins(&["profile"]).user_plugins().no_session().build().await;
        let status = h.kernel.plugin_status();
        assert!(
            status.iter().any(|(name, origin, active)| name == "slow-user" && origin == "user" && *active),
            "yielding third-party plugin must still activate cleanly: {status:?}"
        );
        assert!(
            h.kernel.problems().iter().all(|p| !p.contains("slow-user")),
            "yielding third-party plugin must not record a startup error: {:?}",
            h.kernel.problems()
        );

        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"CM:run("/profile")"#).await;
        let ov = last_overlay(&h).await;
        assert!(
            ov.contains("warning:") && ov.contains("yielded during apply") && ov.contains("slow-user"),
            "expected /profile warning for slow-user yielding in apply:\n{ov}"
        );
        let warning_section = ov.split("yielded during apply").nth(1).unwrap_or("");
        assert!(
            !warning_section.contains("fast-user"),
            "synchronous third-party plugin must not appear in yield warning:\n{ov}"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_issue_200_skill_and_template_slash_prompts_drop_image_attachments() {
    local(async {
        let env = TestEnv::new().await;
        let skills_root = env.config_dir().join("skills");
        let prompts_root = env.config_dir().join("prompts");
        std::fs::create_dir_all(skills_root.join("img-skill")).unwrap();
        std::fs::create_dir_all(&prompts_root).unwrap();
        std::fs::write(
            skills_root.join("img-skill/SKILL.md"),
            "---\nname: img-skill\ndescription: inspect attached image\n---\nInspect the image carefully.\n",
        )
        .unwrap();
        std::fs::write(prompts_root.join("img-tpl.md"), "---\ndescription: template with image\n---\nDescribe: $@\n")
            .unwrap();

        let cfg = json!({
            "plugins": {
                "context": {
                    "skill_dirs": [skills_root],
                    "prompt_dirs": [prompts_root]
                }
            }
        });
        let mut b = env.host().faux(json!([{ "text": "ok1" }, { "text": "ok2" }])).config(cfg).no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = b.build().await;
        expose(&h);
        exec(&h, r#"mare.ui.connected = function() return true end"#).await;
        h.kernel.reload(Some("ui")).await.unwrap();

        let (skill_images, tpl_images): (i64, i64) = eval(
            &h,
            r#"
            local U = C.cordis:get("ui")
            local seen = {}
            C.cordis:on("request/build", function(req, next)
                local last = req.messages[#req.messages]
                local n = 0
                for _, b in ipairs(last and last.content or {}) do
                    if b.type == "image" then n = n + 1 end
                end
                seen[#seen + 1] = n
                return next()
            end)
            local img = { type = "image", mime = "image/png", data = mare.crypto.base64_encode("PNG") }
            C.cordis:emit("input/submit", { text = "/skill:img-skill check this", images = { img } })
            while #seen < 1 do mare.task.sleep(10) end
            C.cordis:emit("input/submit", { text = "/img-tpl check that", images = { img } })
            while #seen < 2 do mare.task.sleep(10) end
            return seen[1], seen[2]
            "#,
        )
        .await;
        h.shutdown().await;
        assert_eq!(
            (skill_images, tpl_images),
            (1, 1),
            "slash skill/template submit dropped attached images (skill_images={skill_images}, tpl_images={tpl_images})"
        );
    })
    .await
}

#[tokio::test]
async fn slash_skill_and_template_preserve_untyped_tui_images_and_file_parts() {
    local(async {
        let env = TestEnv::new().await;
        let skills_root = env.config_dir().join("skills");
        let prompts_root = env.config_dir().join("prompts");
        std::fs::create_dir_all(skills_root.join("img-skill")).unwrap();
        std::fs::create_dir_all(&prompts_root).unwrap();
        std::fs::write(
            skills_root.join("img-skill/SKILL.md"),
            "---\nname: img-skill\ndescription: inspect attached image\n---\nInspect carefully.\n",
        )
        .unwrap();
        std::fs::write(prompts_root.join("img-tpl.md"), "---\ndescription: template\n---\nReview: $@\n").unwrap();

        let cfg = json!({
            "plugins": {
                "context": {
                    "skill_dirs": [skills_root],
                    "prompt_dirs": [prompts_root]
                }
            }
        });
        let mut b =
            env.host().faux(json!([{ "text": "ok1" }, { "text": "ok2" }, { "text": "ok3" }])).config(cfg).no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = b.build().await;
        expose(&h);
        exec(&h, r#"mare.ui.connected = function() return true end"#).await;
        h.kernel.reload(Some("ui")).await.unwrap();

        let summary: String = eval(
            &h,
            r#"
            local cmds = C.cordis:get("commands")
            local seen = {}
            C.cordis:on("request/build", function(req, next)
                local last = req.messages[#req.messages]
                local entry = { text = "", images = 0, mentions = 0 }
                for _, b in ipairs(last and last.content or {}) do
                    if b.type == "text" then entry.text = entry.text .. b.text end
                    if b.type == "image" then entry.images = entry.images + 1 end
                    if b.type == "mention" then entry.mentions = entry.mentions + 1 end
                end
                seen[#seen + 1] = entry
                return next()
            end)
            -- Untyped TUI pasted image (`{ mime, data }` without explicit `type`)
            C.cordis:emit("input/submit", {
                text = "/skill:img-skill look",
                images = { { mime = "image/png", data = mare.crypto.base64_encode("PNG") } },
            })
            while #seen < 1 do mare.task.sleep(10) end
            -- Direct commands:run with typed file ContentPart
            cmds:run("/img-tpl hello", {
                content = {
                    { type = "text", text = "hello" },
                    { type = "file", path = "notes.txt" },
                },
            })
            while #seen < 2 do mare.task.sleep(10) end
            -- Mixed `ev.content` (image A + file) and distinct `ev.images` (image B) must keep both images.
            C.cordis:emit("input/submit", {
                text = "/skill:img-skill both",
                content = {
                    { type = "text", text = "/skill:img-skill both" },
                    { type = "image", mime = "image/png", data = mare.crypto.base64_encode("PNG-A") },
                    { type = "file", path = "notes.txt" },
                },
                images = {
                    { mime = "image/png", data = mare.crypto.base64_encode("PNG-B") },
                },
            })
            while #seen < 3 do mare.task.sleep(10) end
            return mare.json.encode(seen)
            "#,
        )
        .await;
        h.shutdown().await;
        let seen: Value = serde_json::from_str(&summary).unwrap();
        assert_eq!(seen[0]["images"], 1, "{seen}");
        assert!(seen[0]["text"].as_str().unwrap().contains("Inspect carefully."), "{seen}");
        assert_eq!(seen[1]["mentions"], 1, "{seen}");
        assert!(seen[1]["text"].as_str().unwrap().contains("Review: hello"), "{seen}");
        assert_eq!(seen[2]["images"], 2, "distinct images from ev.content and ev.images must both survive: {seen}");
        assert_eq!(seen[2]["mentions"], 1, "{seen}");
        assert!(seen[2]["text"].as_str().unwrap().contains("Inspect carefully."), "{seen}");
    })
    .await
}

#[tokio::test]
async fn slash_skill_preserves_duplicate_pasted_images_to_provider() {
    local(async {
        let env = TestEnv::new().await;
        let skills_root = env.config_dir().join("skills");
        std::fs::create_dir_all(skills_root.join("img-skill")).unwrap();
        std::fs::write(
            skills_root.join("img-skill/SKILL.md"),
            "---\nname: img-skill\ndescription: inspect attached image\n---\nInspect duplicate images.\n",
        )
        .unwrap();

        let cfg = json!({
            "plugins": {
                "context": {
                    "skill_dirs": [skills_root]
                }
            }
        });
        let mut b = env.host().faux(json!([])).config(cfg).no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = b.build().await;
        expose(&h);
        exec(&h, r#"mare.ui.connected = function() return true end"#).await;
        h.kernel.reload(Some("ui")).await.unwrap();

        let summary: String = eval(
            &h,
            r#"
            local captured = {}
            local llm = C.cordis:get("llm")
            llm:register_provider({
                provider = "capture",
                default_model = "m1",
                is_configured = function() return true end,
                models = {
                    { model_id = "m1", name = "Capture", context_window = 100000, max_output = 4096 },
                },
                stream = function(req, sink)
                    local user_imgs = {}
                    local has_skill = false
                    for _, m in ipairs(req.messages or {}) do
                        if m.role == "user" then
                            for _, blk in ipairs(type(m.content) == "table" and m.content or {}) do
                                if blk.type == "image" then
                                    user_imgs[#user_imgs + 1] = tostring(blk.data or "")
                                elseif blk.type == "text" and tostring(blk.text):find("Inspect duplicate images.", 1, true) then
                                    has_skill = true
                                end
                            end
                        end
                    end
                    captured[#captured + 1] = { images = user_imgs, has_skill = has_skill }
                    sink({ type = "text_delta", delta = "ok" })
                    return {
                        role = "assistant",
                        content = { { type = "text", text = "ok" } },
                        stop_reason = "stop",
                        usage = { input = 1, output = 1, cache_read = 0, cache_write = 0 },
                    }
                end,
            })
            assert(llm:set_model("capture/m1"))

            local deadline = mare.task.clock() + 5000
            local function wait_for(cond, msg)
                while not cond() do
                    assert(mare.task.clock() < deadline, msg)
                    mare.task.sleep(10)
                end
            end

            local img_a = mare.crypto.base64_encode("PNG-SAME")
            local img_b = mare.crypto.base64_encode("PNG-OTHER")

            -- 1. TUI passes `ev.images` alone when the same image is pasted twice: both copies must reach the provider.
            C.cordis:emit("input/submit", {
                text = "/skill:img-skill compare both",
                images = {
                    { mime = "image/png", data = img_a },
                    { mime = "image/png", data = img_a },
                },
            })
            wait_for(function() return #captured >= 1 and not A:activity().busy end, "timed out waiting for turn 1")

            -- 2. RPC/bridge passes both `ev.content` and `ev.images` for two identical copies: must stay 2 (not 1 or 4).
            C.cordis:emit("input/submit", {
                text = "/skill:img-skill compare rpc",
                content = {
                    { type = "text", text = "/skill:img-skill compare rpc" },
                    { type = "image", mime = "image/png", data = img_a },
                    { type = "image", mime = "image/png", data = img_a },
                },
                images = {
                    { mime = "image/png", data = img_a },
                    { mime = "image/png", data = img_a },
                },
            })
            wait_for(function() return #captured >= 2 and not A:activity().busy end, "timed out waiting for turn 2")

            -- 3. Mixed: 1 copy in `ev.content`, 2 copies of A + 1 copy of B in `ev.images` -> exact order [A, A, B].
            C.cordis:emit("input/submit", {
                text = "/skill:img-skill mixed",
                content = {
                    { type = "text", text = "/skill:img-skill mixed" },
                    { type = "image", mime = "image/png", data = img_a },
                },
                images = {
                    { mime = "image/png", data = img_a },
                    { mime = "image/png", data = img_a },
                    { mime = "image/png", data = img_b },
                },
            })
            wait_for(function() return #captured >= 3 and not A:activity().busy end, "timed out waiting for turn 3")
            return mare.json.encode({ captured = captured, img_a = img_a, img_b = img_b })
            "#,
        )
        .await;
        h.shutdown().await;
        let out: Value = serde_json::from_str(&summary).unwrap();
        let img_a = out["img_a"].as_str().unwrap();
        let img_b = out["img_b"].as_str().unwrap();
        let c = out["captured"].as_array().unwrap();
        assert_eq!(c[0]["has_skill"], true, "{out}");
        assert_eq!(
            c[0]["images"],
            json!([img_a, img_a]),
            "pasting the same image twice in TUI must deliver both copies to the provider: {out}"
        );
        // Cumulative conversation history now has 2 + 2 = 4 images on turn 2, and +3 = 7 on turn 3.
        assert_eq!(c[1]["has_skill"], true, "{out}");
        assert_eq!(
            c[1]["images"],
            json!([img_a, img_a, img_a, img_a]),
            "RPC duplicate images in both ev.content and ev.images must deliver exact count (2 new): {out}"
        );
        assert_eq!(c[2]["has_skill"], true, "{out}");
        assert_eq!(
            c[2]["images"],
            json!([img_a, img_a, img_a, img_a, img_a, img_a, img_b]),
            "mixed ev.content + ev.images must preserve exact order and multiplicity [A, A, B]: {out}"
        );
    })
    .await
}

#[tokio::test]
async fn slash_skill_restores_draft_and_images_when_unadmitted() {
    local(async {
        let env = TestEnv::new().await;
        let skills_root = env.config_dir().join("skills");
        std::fs::create_dir_all(skills_root.join("img-skill")).unwrap();
        std::fs::write(
            skills_root.join("img-skill/SKILL.md"),
            "---\nname: img-skill\ndescription: inspect attached image\n---\nInspect attached image.\n",
        )
        .unwrap();

        let cfg = json!({
            "plugins": {
                "context": {
                    "skill_dirs": [skills_root]
                }
            }
        });
        let mut b = env.host().faux(json!([{ "text": "unused" }])).config(cfg).no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = b.build().await;
        expose(&h);
        exec(&h, r#"mare.ui.connected = function() return true end"#).await;
        h.kernel.reload(Some("ui")).await.unwrap();

        let summary: String = eval(
            &h,
            r#"
            local restored = {}
            local restored_tx, restored_rx = mare.task.channel()
            local orig_set_editor = mare.ui.set_editor
            mare.ui.set_editor = function(text, opts)
                restored[#restored + 1] = {
                    text = text,
                    prepend = opts and opts.prepend == true,
                    images = opts and opts.images or nil,
                    image_markers = opts and opts.image_markers or nil,
                }
                restored_tx:send(true)
            end

            local deadline = mare.task.clock() + 5000
            local function recv_until(msg)
                local rem = deadline - mare.task.clock()
                assert(rem > 0 and mare.task.timeout(rem, function() return restored_rx:recv() end) == true, msg)
            end

            local img_a = { mime = "image/png", data = mare.crypto.base64_encode("PNG-UNADMITTED") }
            local draft1 = "/skill:img-skill keep my draft [Image #1]"
            local markers1 = { { text = "[Image #1]", offset = #"/skill:img-skill keep my draft " } }

            -- Case 1: Turn fails readiness before admission (`not_sent = true`), e.g. via request/ready denial.
            local deny_once = true
            C.cordis:get("policy"):voter("request/ready", function()
                if deny_once then
                    deny_once = false
                    return { decision = "deny", reason = "model not configured" }
                end
                return nil
            end)
            C.cordis:emit("input/submit", {
                text = draft1,
                images = { img_a },
                image_markers = markers1,
            })
            recv_until("timed out waiting for unadmitted slash draft restoration (not_sent)")
            while A:activity().busy do
                assert(mare.task.clock() < deadline, "timed out waiting for agent idle after unadmitted slash")
                mare.task.sleep(10)
            end

            -- Case 2: Synchronous rejection from agent:prompt (e.g. startup/busy failure).
            local orig_prompt = A.prompt
            A.prompt = function()
                return { error = "agent unavailable" }
            end
            local draft2 = "/skill:img-skill sync fail [Image #1]"
            local markers2 = { { text = "[Image #1]", offset = #"/skill:img-skill sync fail " } }
            C.cordis:emit("input/submit", {
                text = draft2,
                images = { img_a },
                image_markers = markers2,
            })
            recv_until("timed out waiting for synchronous slash prompt failure draft restoration")
            A.prompt = orig_prompt
            mare.ui.set_editor = orig_set_editor
            return mare.json.encode({ restored = restored, expected_data = img_a.data })
            "#,
        )
        .await;
        h.shutdown().await;

        let out: Value = serde_json::from_str(&summary).unwrap();
        let expected_data = out["expected_data"].as_str().unwrap();
        let r = out["restored"].as_array().unwrap();
        assert_eq!(r.len(), 2, "expected both unadmitted cases to restore editor: {out}");

        // Case 1: not_sent must restore original `/skill:...` draft + image + marker (NOT expanded `<skill>` XML).
        assert_eq!(r[0]["text"], "/skill:img-skill keep my draft [Image #1]", "{out}");
        assert_eq!(r[0]["prepend"], true, "{out}");
        assert_eq!(r[0]["images"].as_array().map(Vec::len), Some(1), "{out}");
        assert_eq!(r[0]["images"][0]["data"], expected_data, "{out}");
        assert_eq!(r[0]["image_markers"][0]["text"], "[Image #1]", "{out}");
        assert_eq!(r[0]["image_markers"][0]["offset"], 31, "{out}");

        // Case 2: synchronous rejection must also restore original `/skill:...` draft + image + marker.
        assert_eq!(r[1]["text"], "/skill:img-skill sync fail [Image #1]", "{out}");
        assert_eq!(r[1]["prepend"], true, "{out}");
        assert_eq!(r[1]["images"].as_array().map(Vec::len), Some(1), "{out}");
        assert_eq!(r[1]["images"][0]["data"], expected_data, "{out}");
        assert_eq!(r[1]["image_markers"][0]["text"], "[Image #1]", "{out}");
        assert_eq!(r[1]["image_markers"][0]["offset"], 27, "{out}");
    })
    .await
}

#[tokio::test]
async fn tui_send_editor_explicit_override_preserves_live_draft_while_empty_arg_restores() {
    local(async {
        let env = TestEnv::new().await;
        let skills_root = env.config_dir().join("skills");
        std::fs::create_dir_all(skills_root.join("img-skill")).unwrap();
        std::fs::write(
            skills_root.join("img-skill/SKILL.md"),
            "---\nname: img-skill\ndescription: inspect attached image\n---\nInspect attached image.\n",
        )
        .unwrap();

        let cfg = json!({
            "plugins": {
                "context": {
                    "skill_dirs": [skills_root]
                }
            }
        });
        let mut b = env.host().faux(json!([])).config(cfg).no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = b.build().await;
        expose(&h);
        exec(&h, r#"mare.ui.connected = function() return true end"#).await;
        h.kernel.reload(Some("ui")).await.unwrap();

        let summary: String = eval(
            &h,
            r#"
            local ui = C.cordis:get("ui")
            local live_ed = "unrelated live draft"
            local live_atts = {}
            local set_calls = 0
            local observed_ev = nil

            local orig_frontend = mare.ui.frontend
            local orig_get = mare.ui.get_editor
            local orig_set = mare.ui.set_editor
            mare.ui.frontend = nil
            mare.ui.get_editor = function()
                return live_ed
            end
            mare.ui.set_editor = function(text, opts)
                set_calls = set_calls + 1
                if opts and opts.prepend and live_ed ~= "" and text ~= "" then
                    live_ed = text .. live_ed
                else
                    live_ed = text
                end
                if opts and opts.images then
                    live_atts = opts.images
                elseif text == "" then
                    live_atts = {}
                end
            end

            ui:handler("submit", "observe-tui-fallback", { order = 1 }, function(ev)
                observed_ev = {
                    text = ev.text,
                    draft_consumed = ev.draft_consumed,
                    draft_id = ev.draft_id,
                }
                return false
            end)

            local saw_not_sent = 0
            C.cordis:on("turn/completed", function(res)
                if type(res) == "table" and res.not_sent then
                    saw_not_sent = saw_not_sent + 1
                end
            end)
            C.cordis:get("policy"):voter("request/ready", function()
                return { decision = "deny", reason = "model not configured" }
            end)

            local deadline = mare.task.clock() + 5000
            local function wait_for(cond, msg)
                while not cond() do
                    assert(mare.task.clock() < deadline, msg)
                    mare.task.sleep(10)
                end
            end

            -- 1. Explicit slash override via local `ui:send_editor(text)` must NOT touch or prepend to `live_ed`.
            ui:send_editor("/skill:img-skill explicit")
            wait_for(function() return saw_not_sent >= 1 and not A:activity().busy end, "timed out after explicit slash")
            assert(observed_ev and observed_ev.draft_consumed == false, "explicit send_editor must set draft_consumed=false")
            local after_explicit_slash = live_ed
            local after_explicit_slash_calls = set_calls

            -- 2. Explicit slash override with attachments failing synchronously must NOT leak text or images into `live_ed`.
            local orig_prompt = A.prompt
            A.prompt = function()
                return { error = "agent unavailable" }
            end
            local img = { mime = "image/png", data = mare.crypto.base64_encode("PNG-OVERRIDE") }
            ui:send_editor("/skill:img-skill explicit-with-att", { attachments = { img } })
            mare.task.sleep(50)
            A.prompt = orig_prompt
            local after_sync_slash = live_ed
            local after_sync_slash_atts = #live_atts
            local after_sync_slash_calls = set_calls

            -- 3. Explicit non-slash override via local `ui:send_editor(text)` must NOT restore onto `live_ed` on `not_sent`.
            ui:send_editor("explicit non-slash prompt")
            wait_for(function() return saw_not_sent >= 2 and not A:activity().busy end, "timed out after explicit prompt")
            local after_explicit_plain = live_ed
            local after_explicit_plain_calls = set_calls

            -- 4. Consuming live editor via `ui:send_editor()` (`text == nil`) for a slash command restores on `not_sent`.
            live_ed = "/skill:img-skill from-editor"
            ui:send_editor()
            wait_for(
                function() return saw_not_sent >= 3 and not A:activity().busy and live_ed ~= "" end,
                "timed out restoring slash draft after ui:send_editor()"
            )
            local restored_slash = live_ed

            -- 5. Consuming live editor via `ui:send_editor()` (`text == nil`) for a plain prompt restores on `not_sent`.
            live_ed = "plain editor prompt"
            ui:send_editor()
            wait_for(
                function() return saw_not_sent >= 4 and not A:activity().busy and live_ed ~= "" end,
                "timed out restoring plain draft after ui:send_editor()"
            )
            local restored_plain = live_ed

            mare.ui.frontend = orig_frontend
            mare.ui.get_editor = orig_get
            mare.ui.set_editor = orig_set

            return mare.json.encode({
                after_explicit_slash = after_explicit_slash,
                after_explicit_slash_calls = after_explicit_slash_calls,
                after_sync_slash = after_sync_slash,
                after_sync_slash_atts = after_sync_slash_atts,
                after_sync_slash_calls = after_sync_slash_calls,
                after_explicit_plain = after_explicit_plain,
                after_explicit_plain_calls = after_explicit_plain_calls,
                restored_slash = restored_slash,
                restored_plain = restored_plain,
            })
            "#,
        )
        .await;
        h.shutdown().await;

        let out: Value = serde_json::from_str(&summary).unwrap();
        assert_eq!(out["after_explicit_slash"], "unrelated live draft", "{out}");
        assert_eq!(out["after_explicit_slash_calls"], 0, "{out}");
        assert_eq!(out["after_sync_slash"], "unrelated live draft", "{out}");
        assert_eq!(out["after_sync_slash_atts"], 0, "{out}");
        assert_eq!(out["after_sync_slash_calls"], 0, "{out}");
        assert_eq!(out["after_explicit_plain"], "unrelated live draft", "{out}");
        assert_eq!(out["after_explicit_plain_calls"], 0, "{out}");
        assert_eq!(out["restored_slash"], "/skill:img-skill from-editor", "{out}");
        assert_eq!(out["restored_plain"], "plain editor prompt", "{out}");
    })
    .await
}

#[tokio::test]
async fn tui_send_editor_dispatches_input_submit_with_handled_cooperation() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env.host().faux(json!([{ "text": "done" }])).no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = b.build().await;
        expose(&h);
        exec(&h, r#"mare.ui.connected = function() return true end"#).await;
        h.kernel.reload(Some("ui")).await.unwrap();

        let summary: String = eval(
            &h,
            r#"
            local ui = C.cordis:get("ui")
            local prompt_calls = 0
            local orig_prompt = A.prompt
            A.prompt = function(self, text, opts)
                prompt_calls = prompt_calls + 1
                return orig_prompt(self, text, opts)
            end

            local subscriber_events = {}
            local intercept_next = true
            local off = C.cordis:on("input/submit", function(ev)
                subscriber_events[#subscriber_events + 1] = ev.text
                if intercept_next then
                    ev.handled = true
                    ev.result = { intercepted = true }
                end
            end)

            -- 1. Formal `input/submit` subscriber sets `ev.handled = true` and suppresses agent fallback.
            local res1 = ui:send_editor("blocked by subscriber")
            assert(res1 and res1.handled == true, "send_editor must observe ev.handled = true")
            assert(type(res1.result) == "table" and res1.result.intercepted == true, "send_editor must return ev.result")
            assert(prompt_calls == 0, "handled input/submit must not fall back to agent")

            -- 2. Unhandled `ui:send_editor()` notifies formal subscribers and invokes agent fallback at most once
            --    even when `ui/input.lua` is loaded on a connected TUI host.
            intercept_next = false
            local res2 = ui:send_editor("single dispatch")
            assert(res2 and res2.handled == false, "unhandled send_editor must report handled = false")

            local deadline = mare.task.clock() + 5000
            while A:activity().busy or #A:list_messages().data < 2 do
                assert(mare.task.clock() < deadline, "timed out waiting for single-dispatched turn")
                mare.task.sleep(10)
            end
            mare.task.sleep(50)

            off()
            A.prompt = orig_prompt
            return mare.json.encode({
                prompt_calls = prompt_calls,
                subscriber_events = subscriber_events,
                msg_count = #A:list_messages().data,
            })
            "#,
        )
        .await;
        h.shutdown().await;

        let out: Value = serde_json::from_str(&summary).unwrap();
        assert_eq!(out["prompt_calls"], 1, "agent must run at most once on ui:send_editor: {out}");
        assert_eq!(
            out["subscriber_events"],
            json!(["blocked by subscriber", "single dispatch"]),
            "formal input/submit subscriber must observe both dispatches: {out}"
        );
        assert_eq!(out["msg_count"], 2, "must not duplicate user/assistant messages: {out}");
    })
    .await
}

#[tokio::test]
async fn tui_send_editor_mid_emit_cancel_clears_handling_guard_and_restores_draft() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env.host().faux(json!([{ "text": "after-cancel" }])).no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = b.build().await;
        expose(&h);
        exec(&h, r#"mare.ui.connected = function() return true end"#).await;
        h.kernel.reload(Some("ui")).await.unwrap();

        let summary: String = eval(
            &h,
            r#"
            local ui = C.cordis:get("ui")
            local png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="
            mare.ui.set_editor("cancel mid-emit")

            -- Intercept `mare.ui.set_editor` to verify restoration arguments too.
            local restored = {}
            local orig_set_editor = mare.ui.set_editor
            mare.ui.set_editor = function(text, opts)
                if type(opts) == "table" and opts.prepend then
                    restored[#restored + 1] = { text = text, opts = opts }
                end
                return orig_set_editor(text, opts)
            end

            local weak_ev = setmetatable({}, { __mode = "v" })
            local entered_tx, entered_rx = mare.task.channel()
            local gate_tx, gate_rx = mare.task.channel()
            local block_next = true
            local off = C.cordis:on("input/submit", function(ev)
                if block_next then
                    block_next = false
                    weak_ev[1] = ev
                    entered_tx:send(true)
                    gate_rx:recv()
                end
            end)

            local send_task = mare.task.spawn(function()
                return ui:send_editor(nil, {
                    attachments = { { type = "image", mime = "image/png", data = png_b64 } },
                })
            end)
            assert(entered_rx:recv(), "send_editor did not enter input/submit")
            send_task:abort()
            pcall(send_task.wait, send_task)
            send_task = nil
            gate_tx:send(true)
            mare.task.sleep(20)
            collectgarbage("collect")
            collectgarbage("collect")
            local retained_after_cancel = weak_ev[1] ~= nil

            -- Verify subsequent send_editor still runs cleanly and reaches the agent once.
            local res2 = ui:send_editor("after mid-emit cancel")
            assert(res2 and res2.handled == false, "subsequent send_editor must still run")
            local deadline = mare.task.clock() + 5000
            while A:activity().busy or #A:list_messages().data < 2 do
                assert(mare.task.clock() < deadline, "timed out waiting for followup turn")
                mare.task.sleep(10)
            end

            off()
            mare.ui.set_editor = orig_set_editor

            return mare.json.encode({
                retained_after_cancel = retained_after_cancel,
                restored_count = #restored,
                restored_text = restored[1] and restored[1].text or "",
                restored_images = restored[1] and restored[1].opts and #(restored[1].opts.images or {}) or 0,
                msg_count = #A:list_messages().data,
            })
            "#,
        )
        .await;
        h.shutdown().await;

        let out: Value = serde_json::from_str(&summary).unwrap();
        assert_eq!(out["retained_after_cancel"], false, "cancelled ev must be collected, not retained: {out}");
        assert_eq!(out["restored_count"], 1, "{out}");
        assert_eq!(out["restored_text"], "cancel mid-emit", "{out}");
        assert_eq!(out["restored_images"], 1, "{out}");
        assert_eq!(out["msg_count"], 2, "{out}");
    })
    .await
}

#[tokio::test]
async fn commands_list_available_evaluates_live_busy_state() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["compact"]).faux(json!([])).no_session().build().await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());
        let ok: bool = eval(
            &h,
            r#"
            CM:register("running-only", { availability = "running", run = function() end })
            CM:register("idle-only", { availability = "idle", run = function() end })
            CM:register("idle-alias", { alias_of = "idle-only" })
            CM:register("local-cmd", { local_only = true, run = function() end })
            CM:register("tui-cmd", { availability = "tui", run = function() end })

            local function names(opts)
              local set = {}
              for _, d in ipairs(CM:list(opts).data) do set[d.name] = true end
              return set
            end

            local idle_set = names({ available = true })
            assert(idle_set["idle-only"], "idle-only available when idle")
            assert(not idle_set["running-only"], "running-only excluded when idle")
            assert(not idle_set["local-cmd"], "local_only excluded by default")
            assert(not idle_set["tui-cmd"], "tui command excluded headless")
            local idle_alias = CM:get_match("/idle-alias foo")
            assert(idle_alias and idle_alias.name == "idle-only" and idle_alias.args == "foo", "get_match resolves an available alias")

            local agent = C.cordis:get("agent")
            local orig_activity = agent.activity
            agent.activity = function() return { busy = true } end
            local busy_set = names({ available = true })
            local busy_mid = CM:get_match("/running-only arg")
            local busy_idle = CM:get_match("/idle-only")
            agent.activity = orig_activity
            assert(busy_set["running-only"], "running-only available when busy")
            assert(not busy_set["idle-only"], "idle-only excluded when busy")
            assert(busy_mid and busy_mid.name == "running-only" and busy_mid.args == "arg", "get_match running-only when busy")
            assert(busy_idle == nil, "get_match excludes idle-only when busy")

            assert(CM:get_match("/etc/hosts") == nil, "paths are not slash commands")
            assert(CM:get_match("/") == nil, "bare slash is not a command")
            assert(CM:get_match("plain text") == nil, "plain text is not a command")
            assert(CM:get_match("/local-cmd") == nil, "get_match excludes local_only by default")
            return true
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await
}

/// Issue #488: in non-TUI clients (RPC / ACP), overlay/picker slash commands must either return
/// usable text content or be marked TUI-only (`availability = "tui"`) so clients do not offer them.
#[tokio::test]
async fn headless_rpc_commands_return_text_or_are_marked_tui_only() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("AGENTS.md"), "# Rules\n- prefer tests\n").unwrap();
        let mut b = env
            .host()
            .builtins(&["ui", "copy", "statusline", "usage", "compact", "theme", "theme-default", "lua-console"])
            .faux(json!([]))
            .no_session();
        b.opts.mode = mare_shared::ui::Mode::Rpc;
        let h = b.build().await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());

        let raw: String = eval(
            &h,
            r#"
            local function run_text(line)
                local out = CM:run(line)
                return type(out) == "table" and type(out.result) == "string" and out.result or ""
            end
            local avail = {}
            for _, d in ipairs(CM:list({ available = true }).data) do
                avail[#avail + 1] = d.name
            end
            local tlist = run_text("/theme")
            local tset = run_text("/theme dark")
            local tpref = C.cordis:get("theme"):get().preference
            return mare.json.encode({
                help = run_text("/help"),
                config = run_text("/config"),
                status = run_text("/status"),
                memory = run_text("/memory"),
                memory_add = run_text("/memory add keep it simple"),
                model = run_text("/model"),
                effort = run_text("/effort"),
                debug = run_text("/debug"),
                doctor = run_text("/doctor"),
                theme_list = tlist,
                theme_set = tset,
                theme_pref = tostring(tpref),
                avail = avail,
            })
            "#,
        )
        .await;
        let res: Value = serde_json::from_str(&raw).unwrap();
        let field = |k: &str| res[k].as_str().unwrap_or("");
        let (help, config, status, memory, memory_add, model, effort, debug, doctor, theme_list, theme_set, theme_pref) = (
            field("help"),
            field("config"),
            field("status"),
            field("memory"),
            field("memory_add"),
            field("model"),
            field("effort"),
            field("debug"),
            field("doctor"),
            field("theme_list"),
            field("theme_set"),
            field("theme_pref"),
        );
        let avail_names: Vec<String> =
            res["avail"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();

        assert!(help.contains("/help") && help.contains("/model"), "/help must return command list text: {help:?}");
        assert!(!help.contains("/lua"), "headless /help must omit local_only /lua: {help:?}");
        assert!(!help.contains("/hotkeys"), "headless /help must omit TUI-only /hotkeys: {help:?}");
        assert!(config.contains("option") && config.contains("source"), "/config must return options text: {config:?}");
        assert!(
            status.contains("version") && status.contains("faux/echo"),
            "/status must return status text: {status:?}"
        );
        assert!(memory.contains("AGENTS.md"), "/memory without args must list instruction files: {memory:?}");
        assert!(memory_add.contains("AGENTS.md"), "/memory add must return confirmation text: {memory_add:?}");
        assert!(model.contains("faux/echo"), "/model without args must return current/available models: {model:?}");
        assert!(
            effort.contains("low") && effort.contains("medium") && effort.contains("high"),
            "/effort without args must return current effort and available levels: {effort:?}"
        );
        assert!(
            debug.contains("log:") && debug.contains("crash reports"),
            "/debug must return log/crash text: {debug:?}"
        );
        assert!(
            doctor.contains("version") && doctor.contains("model") && doctor.contains("plugins"),
            "/doctor must return check report text: {doctor:?}"
        );
        assert!(
            theme_list.contains("Theme:") && theme_list.contains("Available:") && theme_list.contains("auto"),
            "/theme without args must return current and available themes in headless RPC: {theme_list:?}"
        );
        assert_eq!(theme_set, "Theme: dark", "/theme <flavor> must return confirmation text");
        assert_eq!(theme_pref, "dark", "/theme dark must persist the selected preference");

        let (bad_theme_code, pref_after_bad): (String, String) = eval(
            &h,
            r#"
            local ok, err = pcall(CM.run, CM, "/theme drak")
            local code = (not ok and type(err) == "table") and tostring(err.code) or "ok"
            return code, tostring(C.cordis:get("theme"):get().preference)
            "#,
        )
        .await;
        assert_eq!(
            bad_theme_code, "commands.command_failed",
            "invalid /theme flavor must fail with commands.command_failed over RPC"
        );
        assert_eq!(pref_after_bad, "dark", "failed /theme drak must leave active theme preference unchanged");

        for text_cmd in ["help", "config", "status", "memory", "model", "effort", "debug", "doctor", "theme"] {
            assert!(
                avail_names.iter().any(|n| n == text_cmd),
                "text-returning /{text_cmd} must be available in headless RPC: {avail_names:?}"
            );
        }

        for tui_only in ["hotkeys", "terminal-setup", "show-reasoning", "commands", "skills", "statusline", "copy"] {
            assert!(
                !avail_names.iter().any(|n| n == tui_only),
                "TUI-only /{tui_only} must not be listed as available in headless RPC mode: {avail_names:?}"
            );
            let code: String = eval(
                &h,
                &format!(
                    r#"local ok, err = pcall(CM.run, CM, "/{tui_only}") return not ok and type(err) == "table" and tostring(err.code) or "ok""#
                ),
            )
            .await;
            assert_eq!(
                code, "commands.command_unavailable",
                "TUI-only /{tui_only} must fail with command_unavailable outside TUI"
            );
        }
        assert!(
            !avail_names.iter().any(|n| n == "notifications"),
            "TUI-only /notifications must not be listed as available in headless RPC mode: {avail_names:?}"
        );
        h.shutdown().await;
    })
    .await
}

/// Regression: connected TUI `/help` must keep listing `local_only` commands such as `/lua`.
#[tokio::test]
async fn tui_help_includes_local_only_commands() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env.host().builtins(&["lua-console"]).faux(json!([])).no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = b.build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());

        let help_text: String = eval(
            &h,
            r#"
            local out = CM:run("/help")
            return type(out) == "table" and type(out.result) == "string" and out.result or ""
            "#,
        )
        .await;
        let overlay = last_overlay(&h).await;
        assert!(overlay.contains("/lua"), "TUI /help overlay must include local_only /lua:\n{overlay}");
        assert!(help_text.contains("/lua"), "TUI /help text must include local_only /lua:\n{help_text}");
        assert!(overlay.contains("/hotkeys"), "TUI /help overlay must include TUI-only /hotkeys:\n{overlay}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn tilde_completion_uses_native_home_when_home_env_unset() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env.host().faux(json!([])).no_session();
        b.opts.mode = mare_shared::ui::Mode::Tui;
        let h = b.build().await;
        expose(&h);
        fake_ui(&h).await;

        let got: String = eval(
            &h,
            r#"
            local orig_getenv = os.getenv
            local orig_list = mare.fs.list
            local listed = {}
            os.getenv = function(name)
                if name == "HOME" then return nil end
                return orig_getenv(name)
            end
            mare.fs.list = function(dir)
                listed[#listed + 1] = dir
                if dir == "~/" or dir == "~\\" then
                    return {
                        { name = "native-home-file.txt", kind = "file" },
                        { name = "subdir", kind = "dir" },
                    }
                end
                return orig_list(dir)
            end
            local orig_os = mare.os
            mare.os = "linux"
            local items = mare.ui.completion.collect({
                token = "~/",
                start = 5,
                line_index = 0,
                text = "open ~/",
                force = true,
            })
            local bare_items = mare.ui.completion.collect({
                token = "~",
                start = 5,
                line_index = 0,
                text = "open ~",
                force = true,
            })
            mare.os = "windows"
            local win_items = mare.ui.completion.collect({
                token = "~\\",
                start = 5,
                line_index = 0,
                text = "open ~\\",
                force = true,
            })
            local win_bare_items = mare.ui.completion.collect({
                token = "~",
                start = 5,
                line_index = 0,
                text = "open ~",
                force = true,
            })
            mare.os = orig_os
            -- Overlapping path completions must not clobber each other across async `mare.fs.list` yields
            -- or leak `dir` / `base` into `_G`.
            local enter_tx, enter_rx = mare.task.channel()
            local release_tx, release_rx = mare.task.channel()
            local res_a, res_b
            mare.fs.list = function(list_arg)
                if list_arg == "a/" then
                    enter_tx:send(true)
                    release_rx:recv()
                    return { { name = "alpha", kind = "file" } }
                elseif list_arg == "b/" then
                    return { { name = "beta", kind = "file" } }
                end
                return orig_list(list_arg)
            end
            local task_a = mare.task.spawn(function()
                res_a = mare.ui.completion.collect({
                    token = "a/al",
                    start = 5,
                    line_index = 0,
                    text = "open a/al",
                    force = true,
                })
            end)
            enter_rx:recv()
            res_b = mare.ui.completion.collect({
                token = "b/be",
                start = 5,
                line_index = 0,
                text = "open b/be",
                force = true,
            })
            release_tx:send(true)
            task_a:wait()

            os.getenv = orig_getenv
            mare.fs.list = orig_list
            return mare.json.encode({
                listed = listed,
                items = items,
                bare_items = bare_items,
                win_items = win_items,
                win_bare_items = win_bare_items,
                res_a = res_a,
                res_b = res_b,
                leaked_dir = _G.dir ~= nil,
                leaked_base = _G.base ~= nil,
            })
            "#,
        )
        .await;
        let v: Value = serde_json::from_str(&got).unwrap();
        assert_eq!(
            v["listed"],
            json!(["~/", "~/", "~\\", "~\\"]),
            "tilde completion must pass raw tilde dir to mare.fs.list instead of rewriting via HOME: {v}"
        );
        assert_eq!(v["items"][0]["label"], "~/native-home-file.txt", "{v}");
        assert_eq!(v["items"][1]["label"], "~/subdir/", "{v}");
        assert_eq!(v["bare_items"][1]["label"], "~/subdir/", "{v}");
        assert_eq!(v["win_items"][0]["label"], "~\\native-home-file.txt", "{v}");
        assert_eq!(v["win_items"][1]["label"], "~\\subdir\\", "{v}");
        assert_eq!(v["win_bare_items"][1]["label"], "~\\subdir\\", "{v}");
        assert_eq!(v["res_a"][0]["label"], "a/alpha", "{v}");
        assert_eq!(v["res_b"][0]["label"], "b/beta", "{v}");
        assert_eq!(v["leaked_dir"], false, "complete_paths must not pollute _G.dir: {v}");
        assert_eq!(v["leaked_base"], false, "complete_paths must not pollute _G.base: {v}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn commands_run_validates_closed_command_input_and_preserves_delivery_and_duplicate_images() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());

        let summary: String = eval(
            &h,
            r#"
            local received = {}
            CM:register("cap-input", {
                description = "capture CommandInput",
                run = function(args, input)
                    received[#received + 1] = { args = args, input = input }
                end,
            })

            local bad_extra_ok, bad_extra_err = pcall(CM.run, CM, "/cap-input hi", { extra_private = 1 })
            assert(not bad_extra_ok, "closed CommandInput must reject undeclared extra fields")
            local bad_delivery_ok, bad_delivery_err = pcall(CM.run, CM, "/cap-input hi", { delivery = "invalid" })
            assert(not bad_delivery_ok, "CommandInput must reject invalid delivery values")

            local img1 = { mime = "image/png", data = "AAA=" }
            local img2 = { mime = "image/jpeg", data = "BBB=" }
            local img3 = { mime = "image/png", data = "AAA=" }
            C.cordis:emit("input/submit", {
                text = "/cap-input dup",
                content = {
                    { type = "text", text = "/cap-input dup [Image #1][Image #2][Image #3]" },
                    { type = "image", mime = "image/png", data = "AAA=" },
                    { type = "image", mime = "image/jpeg", data = "BBB=" },
                    { type = "image", mime = "image/png", data = "AAA=" },
                },
                images = { img1, img2, img3 },
                image_markers = {
                    { text = "[Image #1]", offset = 15 },
                    { text = "[Image #2]", offset = 25 },
                    { text = "[Image #3]", offset = 35 },
                },
            })
            C.cordis:emit("input/submit", {
                text = "/cap-input steered",
                mode = "steer",
            })

            return mare.json.encode({
                extra_code = type(bad_extra_err) == "table" and bad_extra_err.code or tostring(bad_extra_err),
                delivery_code = type(bad_delivery_err) == "table" and bad_delivery_err.code or tostring(bad_delivery_err),
                received = received,
            })
            "#,
        )
        .await;
        h.shutdown().await;

        let out: Value = serde_json::from_str(&summary).unwrap();
        assert_eq!(out["extra_code"], "invalid_arguments", "{out}");
        assert_eq!(out["delivery_code"], "invalid_arguments", "{out}");
        let rec = out["received"].as_array().unwrap();
        assert_eq!(rec.len(), 2, "{out}");
        assert_eq!(rec[0]["input"]["delivery"], "auto", "{out}");
        assert_eq!(rec[1]["input"]["delivery"], "steer", "{out}");
        let imgs = rec[0]["input"]["images"].as_array().unwrap();
        assert_eq!(imgs.len(), 3, "duplicate images must stay intact in order: {out}");
        assert_eq!(imgs[0]["type"], "image");
        assert_eq!(imgs[0]["data"], "AAA=");
        assert_eq!(imgs[1]["type"], "image");
        assert_eq!(imgs[1]["data"], "BBB=");
        assert_eq!(imgs[2]["type"], "image");
        assert_eq!(imgs[2]["data"], "AAA=");
        let content = rec[0]["input"]["content"].as_array().unwrap();
        let content_imgs: Vec<&Value> = content.iter().filter(|b| b["type"] == "image").collect();
        assert_eq!(content_imgs.len(), 3, "matched content images must not be doubled: {out}");
    })
    .await
}

#[tokio::test]
async fn commands_awaiting_async_is_scoped_strictly_to_active_command_coroutine() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());

        let summary: String = eval(
            &h,
            r#"
            local entered_tx, entered_rx = mare.task.channel()
            local release_tx, release_rx = mare.task.channel()
            local cmd_co, before_yield, after_yield

            CM:register("yield-probe", {
                description = "inspect commands:awaiting_async across a yield",
                run = function()
                    cmd_co = coroutine.running()
                    before_yield = CM:awaiting_async()
                    entered_tx:send(true)
                    release_rx:recv()
                    after_yield = CM:awaiting_async()
                    return "done"
                end,
            })

            local task = mare.task.spawn(function()
                return CM:run("/yield-probe")
            end)

            entered_rx:recv()
            local other_co = coroutine.running()
            local other_during_suspend = CM:awaiting_async()

            local spawned_during_suspend
            local bystander = mare.task.spawn(function()
                spawned_during_suspend = CM:awaiting_async()
            end)
            bystander:wait()

            release_tx:send(true)
            local run_res = task:wait()
            local after_complete = CM:awaiting_async()

            return mare.json.encode({
                same_co_not_nil = cmd_co ~= nil and cmd_co ~= other_co,
                before_yield = before_yield,
                after_yield = after_yield,
                other_during_suspend = other_during_suspend,
                spawned_during_suspend = spawned_during_suspend,
                after_complete = after_complete,
                result = run_res and run_res.result or nil,
            })
            "#,
        )
        .await;
        h.shutdown().await;

        let v: Value = serde_json::from_str(&summary).unwrap();
        assert_eq!(v["same_co_not_nil"], true, "{v}");
        assert_eq!(v["before_yield"], true, "awaiting_async must be true before yielding inside CM:run: {v}");
        assert_eq!(v["after_yield"], true, "awaiting_async must remain true after yielding inside CM:run: {v}");
        assert_eq!(
            v["other_during_suspend"], false,
            "unrelated caller coroutine must observe awaiting_async=false while command is suspended: {v}"
        );
        assert_eq!(
            v["spawned_during_suspend"], false,
            "spawned concurrent coroutine must observe awaiting_async=false while command is suspended: {v}"
        );
        assert_eq!(v["after_complete"], false, "awaiting_async must reset to false after command completion: {v}");
        assert_eq!(v["result"], "done", "{v}");
    })
    .await
}

/// Issue #857: `/effort` accepts `--session` in either position (`/effort high --session` and `/effort --session high`).
#[tokio::test]
async fn effort_accepts_session_flag_before_or_after_level() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        let saved_before: String = eval(&h, "return tostring(L:effort())").await;

        exec(&h, r#"N = {} CM:run("/effort high --session")"#).await;
        let (eff1, notice1): (String, String) = eval(&h, "return tostring(L:effort()), table.concat(N, '\\n')").await;
        assert_eq!(eff1, "high", "/effort high --session failed: {notice1}");
        assert!(notice1.contains("this session"), "{notice1}");

        exec(&h, r#"N = {} CM:run("/effort --session low")"#).await;
        let (eff2, notice2): (String, String) = eval(&h, "return tostring(L:effort()), table.concat(N, '\\n')").await;
        assert_eq!(eff2, "low", "/effort --session low failed: {notice2}");
        assert!(notice2.contains("this session"), "{notice2}");

        // Global/saved effort remained unchanged.
        let (ok_reset, eff_after_reset): (bool, String) =
            eval(&h, "L:reset_session_effort(); return true, tostring(L:effort())").await;
        assert!(ok_reset);
        assert_eq!(eff_after_reset, saved_before, "session-scoped /effort must not persist globally");
        h.shutdown().await;
    })
    .await
}

/// Issue #863: Built-in slash commands that accept arguments declare `args` hints (and `auto_execute` where optional).
#[tokio::test]
async fn builtin_argument_commands_declare_args_hints() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["approvals", "compact", "conversations", "copy", "mcp", "plugins"]).build().await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());
        let report: String = eval(
            &h,
            r#"
            local expected = {
                ["add-dir"] = true,
                approval = true,
                btw = true,
                compact = true,
                copy = true,
                export = true,
                label = false,
                login = true,
                logout = true,
                mcp = true,
                name = true,
                plugins = true,
                reload = true,
                resume = true,
                session = true,
                ["show-reasoning"] = true,
                undo = true,
            }
            local missing = {}
            for name, want_auto in pairs(expected) do
                local d = CM:get(name)
                if not d or type(d.args) ~= "string" or d.args == "" then
                    missing[#missing + 1] = name .. ":missing_args"
                elseif d.auto_execute ~= want_auto then
                    missing[#missing + 1] = name .. ":auto=" .. tostring(d.auto_execute)
                end
            end
            return table.concat(missing, ",")
            "#,
        )
        .await;
        assert!(report.is_empty(), "command args/auto_execute mismatches: {report}");
        h.shutdown().await;
    })
    .await
}

/// Issue #884: `/export` omits internal `context_disclosure` entries just like live transcript and Ctrl+T.
#[tokio::test]
async fn export_filters_out_context_disclosure_entries() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "echo: hello export" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        h.prompt("hello export", json!({})).await.unwrap();

        let out_path = env.cwd.join("exported.md");
        global(&h, "OUT_PATH", out_path.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            local msgs = A:list_messages().data
            local with_disc = {
                msgs[1],
                {
                    role = "user",
                    context_disclosure = true,
                    content = { { type = "text", text = "<system-reminder>Available subagent models: none</system-reminder>" } },
                },
                msgs[2],
            }
            A.list_messages = function() return { data = with_disc } end
            CM:run("/export " .. OUT_PATH)
            "#,
        )
        .await;
        wait_until(WAIT_SECS, "exported.md written", || {
            let p = out_path.clone();
            async move { p.exists() }
        })
        .await;
        let exported = std::fs::read_to_string(&out_path).unwrap();
        assert!(exported.contains("hello export"), "{exported}");
        assert!(exported.contains("echo: hello export"), "{exported}");
        assert!(!exported.contains("context_disclosure") && !exported.contains("Available subagent models"), "{exported}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn wave3e_slash_commands_clean_errors_feedback_and_doctor_web_backends() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().all_builtins().faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        let export_blocker = env.cwd.join("export-blocker");
        std::fs::write(&export_blocker, "not a directory").unwrap();
        global(&h, "BAD_EXPORT", export_blocker.join("wave3e_out.md").to_string_lossy().into_owned());

        let summary: String = eval(
            &h,
            r#"
            local function run_err(cmd)
                local ok, err = pcall(function() return CM:run(cmd) end)
                assert(not ok, cmd .. " expected error, got ok")
                return type(err) == "table" and tostring(err.message or err.code) or tostring(err)
            end

            -- #854: clean slash command errors without internal file:line or kernel.reload prefix
            local e_ask = run_err("/approval ASK")
            local e_bogus = run_err("/approval bogus")
            local e_wmode = run_err("/web mode bogus")
            local e_wsearch = run_err("/web search")
            CM:run("/reload nosuchplugin")
            mare.task.sleep(50)

            -- #856: /approval <policy> emits confirmation notice
            CM:run("/approval never")
            CM:run("/approval untrusted")
            CM:run("/approval ask")

            -- #858: /web search|fetch <nonexistent> rejects unknown provider
            local e_ws_missing = run_err("/web search nonexistent_provider_xyz")
            local e_wf_missing = run_err("/web fetch nonexistent_provider_xyz")

            -- #859: /mcp missing server prints usage; /export omits (os error N)
            CM:run("/mcp login")
            CM:run("/mcp reconnect")
            CM:run("/mcp enable")
            CM:run("/export " .. BAD_EXPORT)
            mare.task.sleep(100)

            -- #859 & #997: status payloads preserved for completed/cancelled, rejected surfaced cleanly
            CM:register("_wave3e_reject_probe", {
                description = "probe",
                run = function() return { status = "rejected", reason = "blocked here" } end,
            })
            CM:register("_wave3e_completed_probe", {
                description = "probe completed",
                run = function() return { status = "completed" } end,
            })
            CM:register("_wave3e_cancelled_probe", {
                description = "probe cancelled",
                run = function() return { status = "cancelled" } end,
            })
            local e_rejected = run_err("/_wave3e_reject_probe")
            local res_completed = CM:run("/_wave3e_completed_probe")
            local res_cancelled = CM:run("/_wave3e_cancelled_probe")
            local avail = require("commands.availability")
            local norm_rejected = avail.normalize_result({
                status = "rejected",
                reason = "blocked here",
            })
            local norm_completed = avail.normalize_result({ status = "completed" })
            local norm_cancelled = avail.normalize_result({ status = "cancelled" })

            -- #860: kernel/doctor reports formatted web search/fetch backend strings
            local checks = {}
            C.cordis:get("bus"):emit("kernel/doctor", checks)
            local web_checks = {}
            for _, c in ipairs(checks) do
                if c.name == "web search backends" or c.name == "web fetch backends" then
                    web_checks[c.name] = tostring(c.detail)
                end
            end

            -- #859: ui/tool_nodes strips denied:, WEB_*, and (os error N) on error card
            local D = { ctx = C.cordis, cfg = { preview_lines = 3 }, U = mare.ui }
            local tn = require("ui.tool_nodes")(D)
            local card = tn.tool_node(
                { id = "1", name = "web_fetch", arguments = { url = "https://example.test" } },
                { is_error = true, content = { { type = "text", text = "denied: WEB_BLOCKED_URL: blocked (os error 13)" } } },
                true
            )
            local card_text = mare.ui.render_text(card, 120)

            return mare.json.encode({
                e_ask = e_ask,
                e_bogus = e_bogus,
                e_wmode = e_wmode,
                e_wsearch = e_wsearch,
                e_ws_missing = e_ws_missing,
                e_wf_missing = e_wf_missing,
                e_rejected = e_rejected,
                res_completed = res_completed,
                res_cancelled = res_cancelled,
                norm_rejected = norm_rejected,
                norm_completed = norm_completed,
                norm_cancelled = norm_cancelled,
                notices = N,
                web_checks = web_checks,
                card_text = card_text,
            })
            "#,
        )
        .await;
        h.shutdown().await;

        let v: Value = serde_json::from_str(&summary).unwrap();
        for key in ["e_ask", "e_bogus", "e_wmode", "e_wsearch"] {
            let s = v[key].as_str().unwrap_or("");
            assert!(!s.contains(".lua:"), "{key} leaked file:line: {s}");
        }
        assert!(v["e_ask"].as_str().unwrap().contains("approval policy must be"), "{v}");
        assert!(v["e_wmode"].as_str().unwrap().contains("usage: /web mode"), "{v}");
        assert!(v["e_wsearch"].as_str().unwrap().contains("usage: /web search"), "{v}");

        assert!(v["e_ws_missing"].as_str().unwrap().contains("unknown search backend"), "{v}");
        assert!(v["e_wf_missing"].as_str().unwrap().contains("unknown fetch backend"), "{v}");
        assert_eq!(v["e_rejected"], json!("blocked here"), "{v}");
        assert_eq!(v["res_completed"]["result"], json!({ "status": "completed" }), "{v}");
        assert_eq!(v["res_cancelled"]["result"], json!({ "status": "cancelled" }), "{v}");
        assert_eq!(v["norm_rejected"]["ok"], json!(false), "{v}");
        assert_eq!(v["norm_rejected"]["message"], json!("blocked here"), "{v}");
        assert_eq!(v["norm_completed"]["ok"], json!(true), "{v}");
        assert_eq!(v["norm_completed"]["result"], json!({ "status": "completed" }), "{v}");
        assert_eq!(v["norm_cancelled"]["ok"], json!(true), "{v}");
        assert_eq!(v["norm_cancelled"]["result"], json!({ "status": "cancelled" }), "{v}");

        let joined_notices = v["notices"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined_notices.contains("Approval policy: never"), "{joined_notices}");
        assert!(joined_notices.contains("Approval policy: untrusted"), "{joined_notices}");
        assert!(joined_notices.contains("Approval policy: ask"), "{joined_notices}");
        assert!(joined_notices.contains("usage: /mcp login <server>"), "{joined_notices}");
        assert!(joined_notices.contains("usage: /mcp reconnect <server>"), "{joined_notices}");
        assert!(joined_notices.contains("usage: /mcp enable <server>"), "{joined_notices}");
        assert!(
            joined_notices.contains("Reload failed:")
                && joined_notices.contains("nosuchplugin")
                && !joined_notices.contains("kernel.reload failed:"),
            "{joined_notices}"
        );
        assert!(
            joined_notices.contains("Export failed:") && !joined_notices.contains("(os error "),
            "{joined_notices}"
        );

        let search_detail = v["web_checks"]["web search backends"].as_str().unwrap_or("");
        let fetch_detail = v["web_checks"]["web fetch backends"].as_str().unwrap_or("");
        assert_eq!(search_detail, "none", "{v}");
        assert!(!fetch_detail.contains("table: 0x") && fetch_detail.contains("http-text"), "{v}");

        let card_text = v["card_text"].as_str().unwrap_or("");
        assert!(
            !card_text.contains("WEB_BLOCKED_URL:") && !card_text.contains("denied:") && !card_text.contains("(os error "),
            "error card must strip internal codes/os error suffixes: {card_text}"
        );
    })
    .await
}

/// Issue #819 & #1016: `/reload` (including `/reload config` and `/reload <plugin>`) must be
/// refused via command `availability = "idle"` regardless of `mare.ui.connected()`, and the
/// reload gate must remain held across active tool execution so `mare.reload()`,
/// `mare.reload_config()`, and `kernel:reload()` cannot abort a running tool.
#[tokio::test]
async fn reload_refused_during_active_tool_turn_regardless_of_ui_connection() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "slow_bash_probe", "arguments": {} }] },
            { "text": "tool-turn-completed" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());

        exec(
            &h,
            r#"
            N = {}
            mare.ui.connected = function() return false end
            mare.ui.notify = function(t) N[#N + 1] = tostring(t) end
            local rel_tx, rel_rx = mare.task.channel()
            mare._tool_release = rel_tx
            mare._tool_started = false
            mare._tool_cancelled = false
            mare._tool_done = false
            T:register("slow_bash_probe", {
                description = "Simulates a long-running bash tool call",
                parameters = { type = "object", properties = {} },
                execute = function(_args, tctx)
                    mare._tool_started = true
                    while not rel_rx:try_recv() do
                        if tctx.cancel and tctx.cancel:is_cancelled() then
                            mare._tool_cancelled = true
                            break
                        end
                        mare.task.sleep(10)
                    end
                    mare._tool_done = true
                    return { content = "probe-finished" }
                end,
            })
            mare._turn_handle = A:prompt("run slow tool")
            "#,
        )
        .await;

        wait_until(WAIT_SECS, "slow_bash_probe to start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return mare._tool_started == true").await }
        })
        .await;

        // 1. Slash command /reload forms must all refuse up front via availability even with ui.connected() == false.
        for cmd in ["/reload", "/reload config", "/reload agent"] {
            let (ok, code, msg): (bool, String, String) = eval(
                &h,
                &format!(
                    r#"
                    local ok, err = pcall(CM.run, CM, {cmd:?})
                    return ok, type(err) == "table" and tostring(err.code) or "", type(err) == "table" and tostring(err.message) or tostring(err)
                    "#
                ),
            )
            .await;
            assert!(!ok, "{cmd} must be refused while tool turn is busy");
            assert_eq!(code, "commands.command_unavailable", "{cmd}: {msg}");
            assert!(
                msg.contains("/reload isn't available while a turn is running"),
                "{cmd} unexpected refusal message: {msg}"
            );
        }

        // 2. Direct Lua/kernel reload APIs must also be blocked by the reload gate held across tool execution.
        let (ok_full, code_full, ok_cfg, code_cfg, ok_kern, code_kern): (
            bool,
            String,
            bool,
            String,
            bool,
            String,
        ) = eval(
            &h,
            r#"
            local ok1, e1 = pcall(mare.reload)
            local ok2, e2 = pcall(mare.reload_config)
            local ok3, e3 = pcall(function() return C.cordis:get("kernel"):reload("agent") end)
            return ok1, type(e1) == "table" and tostring(e1.code) or tostring(e1),
                ok2, type(e2) == "table" and tostring(e2.code) or tostring(e2),
                ok3, type(e3) == "table" and tostring(e3.code) or tostring(e3)
            "#,
        )
        .await;
        assert!(!ok_full && code_full == "busy", "mare.reload must be busy during tool execution: {code_full}");
        assert!(!ok_cfg && code_cfg == "busy", "mare.reload_config must be busy during tool execution: {code_cfg}");
        assert!(!ok_kern && code_kern == "busy", "kernel:reload must be busy during tool execution: {code_kern}");

        // Tool must not have been cancelled or aborted.
        let (cancelled, done): (bool, bool) =
            eval(&h, "return mare._tool_cancelled == true, mare._tool_done == true").await;
        assert!(!cancelled, "refused reload must not cancel active tool");
        assert!(!done, "active tool must still be awaiting release");

        // Release tool and verify turn completes cleanly, then /reload succeeds once idle.
        let (status, text): (String, String) = eval(
            &h,
            r#"
            mare._tool_release:send(true)
            local done = A:wait(mare._turn_handle.turn_id)
            return tostring(done.status), tostring(done.text)
            "#,
        )
        .await;
        assert_eq!(status, "completed");
        assert_eq!(text, "tool-turn-completed");
        assert!(!eval::<bool>(&h, "return mare._tool_cancelled == true").await);
        h.shutdown().await;
    })
    .await;
}
