//! Batch U2a: the commands half — argument trimming, command availability, /effort as an alias,
//! /thinking's supported levels and per-model memory, usage across sessions, /context's
//! summary / free-space / over-window rows, /review's read-only session, the per-turn change
//! diffs. The TUI side (overlays, pickers) is in `suite::tui`.

use serde_json::{Value, json};

use crate::common::*;

mod usage;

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
    json!({ "type": "message", "id": id, "parent": parent,
            "message": { "role": "assistant", "provider": "faux", "model": "echo",
                         "content": [{ "type": "text", "text": text }],
                         "usage": { "input": input, "output": output, "cache_read": 0, "cache_write": 0 } } })
}

#[tokio::test]
async fn arguments_are_trimmed_and_idle_only_commands_wait_for_the_turn() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "slow answer ".repeat(100), "delay_ms": 40 }])).build().await;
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
            async move { eval::<bool>(&h, "return A:busy()").await }
        })
        .await;
        exec(&h, r#"CM:run("/probe now")"#).await;
        assert!(notices(&h).await.contains("isn't available while a turn is running"));
        let n: usize = eval(&h, "return #GOT").await;
        assert_eq!(n, 1, "not run during the turn");
        // /effort is an alias now: hidden from the list, runs /thinking
        let listed: bool =
            eval(&h, r#"for _, d in ipairs(CM:list()) do if d.name == "effort" then return true end end return false"#)
                .await;
        assert!(!listed, "/effort is an alias, not a listed command");
        let alias: String = eval(&h, r#"return CM:get("effort").alias_of"#).await;
        assert_eq!(alias, "thinking");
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
        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        for cmd in ["/resume s1", "/sessions", "/continue", "/tree", "/undo", "/fork", "/clone", "/label x", "/retry"] {
            exec(&h, &format!("N = {{}} CM:run({cmd:?})")).await;
            let name = cmd.trim_start_matches('/').split(' ').next().unwrap();
            assert_eq!(
                notices(&h).await,
                format!("/{name} isn't available without a saved session (--no-session)"),
                "{cmd}"
            );
        }
        // the session service refuses a load on its own (pickers, plugins calling it directly)
        let err: String =
            eval(&h, &format!("local ok, e = pcall(S.load, S, {:?}) return tostring(e)", path.to_str().unwrap())).await;
        assert!(err.contains("--no-session"), "{err}");
        // completion keeps the command, dimmed
        let menu = h.bail_json("input/complete", json!({ "token": "/resu", "start": 0, "line_index": 0 })).await;
        let item = menu.and_then(|m| m.as_array().and_then(|a| a.first().cloned())).expect("a menu item");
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
               CM:run("/mainonly") CM:run("/both") CM:run("/resume")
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
        let h = env.host().faux(json!([])).args(json!({ "no_session": true, "continue": true })).build().await;
        expose(&h);
        let err: String = eval(&h, "return S:info().resume_error or ''").await;
        assert!(err.contains("--no-session"), "{err}");
        h.shutdown().await;
        assert_eq!(std::fs::read(&path).unwrap(), before, "-c --no-session leaves the file alone");

        // a persistence fault: the session commands wait until the writes recover
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"A.persist_error = function() return "disk full" end N = {} CM:run("/label x")"#).await;
        assert_eq!(notices(&h).await, "/label isn't available while session writes are failing");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn thinking_adjusts_unsupported_levels_out_loud_and_remembers_one_per_model() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).build().await;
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
        exec(&h, r#"CM:run("/thinking banana")"#).await;
        assert!(notices(&h).await.contains("unknown effort \"banana\""));
        // remembered for faux/echo; another model without reasoning; back on echo it returns
        exec(&h, r#"CM:run("/thinking low")"#).await;
        let saved: String = eval(&h, r#"return mare.state.read().model_params["faux/echo"].effort"#).await;
        assert_eq!(saved, "low");
        exec(&h, r#"L:set_effort("medium", { save = false }) L:set_model("faux/echo2") L:set_model("faux/echo")"#)
            .await;
        let eff: String = eval(&h, "return L:raw_effort()").await;
        assert_eq!(eff, "medium", "the session selection stays with faux/echo");
        // a model without reasoning effort: /thinking says so instead of setting anything
        exec(&h, r#"L:set_model("faux/echo2") CM:run("/thinking high")"#).await;
        assert!(notices(&h).await.contains("has no reasoning effort"));
        // --session doesn't touch state.json
        exec(&h, r#"L:set_model("faux/echo") CM:run("/thinking --session high")"#).await;
        let (eff, saved): (String, String) =
            eval(&h, r#"return L:raw_effort(), mare.state.read().model_params["faux/echo"].effort"#).await;
        assert_eq!((eff.as_str(), saved.as_str()), ("high", "low"));
        h.shutdown().await;
    })
    .await
}

/// Model parameters in the commands (SPEC §3.3.2 模型参数): /model's preview of the current model
/// lists value ← source, wire fields and options; /effort on a model with other parameters names
/// them; the choice lands in state.json `model_params`; /profile lists clamps.
#[tokio::test]
async fn model_preview_effort_and_profile_show_the_parameters() {
    local(async {
        let env = TestEnv::new().await;
        let models = json!({ "faux/echo2": { "params": { "thinking": { "type": "bool", "default": true } } } });
        let h = env.host().faux(json!([])).config(json!({ "models": models })).build().await;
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
        exec(&h, r#"L:set_model("faux/echo2") CM:run("/effort high") CM:run("/thinking")"#).await;
        let n = notices(&h).await;
        assert_eq!(n.matches("faux/echo2 has no effort parameter; its parameters: thinking").count(), 2, "{n}");
        // a session effort the model doesn't offer: clamped per request, and /profile says so
        exec(
            &h,
            r#"L:set_model("faux/echo") L:set_effort("xhigh", { save = false })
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
        let h = env.host().faux(json!([])).resume().build().await;
        global(&h, "U", h.service_table("usage").unwrap());
        let (input, output, req): (u64, u64, u64) =
            eval(&h, "local t = U:totals() return t.input, t.output, t.requests").await;
        assert_eq!((input, output, req), (4000, 500, 2), "-c recounts the session");
        h.shutdown().await;

        let h = env.host().faux(json!([{ "text": "fresh" }])).build().await;
        expose(&h);
        global(&h, "U", h.service_table("usage").unwrap());
        h.prompt("hello", json!({})).await.unwrap();
        let before: u64 = eval(&h, "return U:totals().requests").await;
        assert_eq!(before, 1);
        // in-process resume: the other session's numbers, without this one's
        global(&h, "P", path.to_string_lossy().to_string());
        exec(&h, "S:load(P)").await;
        let (input, req): (u64, u64) = eval(&h, "local t = U:totals() return t.input, t.requests").await;
        assert_eq!((input, req), (4000, 2), "nothing carried over from the session before");
        // a compaction summary request reported by llm counts (outside the conversation)
        exec(&h, r#"C.cordis:get("bus"):emit("llm/usage", { usage = { input = 50, output = 5 }, model = "faux/echo", purpose = "compact" })"#)
            .await;
        let (input, side): (u64, u64) = eval(&h, "local t = U:totals() return t.input, t.side_requests").await;
        assert_eq!((input, side), (4050, 1));
        // a new session starts at 0
        exec(&h, "S:new()").await;
        let req: u64 = eval(&h, "return U:totals().requests").await;
        assert_eq!(req, 0);
        // subscription-only: not "$0.0000"
        exec(
            &h,
            r#"C.cordis:get("bus"):emit("agent/message", { message = { role = "assistant", provider = "openai", model = "x",
                 subscription = true, usage = { input = 10, output = 1 } } })"#,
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
        let h = env.host().faux(json!([])).no_session().build().await;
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
            eval(&h, r#"local b = CM:get("context").run("") return b.summary, b.free, b.total"#).await;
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
        let over: i64 = eval(&h, r#"return CM:get("context").run("").over"#).await;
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
        let h = env.host().faux(json!([{ "text": "ok" }])).build().await;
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
        let h = env.host().faux(json!([])).build().await;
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
        let h = env.host().config(cfg).faux(json!([])).build().await;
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
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"CM:run("/debug")"#).await;
        let ov = last_overlay(&h).await;
        let newest_report = format!("{}/report.txt", newest.display());
        let old_report = format!("{}/report.txt", old.display());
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
            ov.contains(&format!("{}/report.txt (no report.txt)", crashes.join("1900000000000").display())),
            "{ov}"
        );
        let twelve = format!("{}/report.txt", crashes.join("12").display());
        let eleven = format!("{}/report.txt", crashes.join("11").display());
        assert!(ov.find(&twelve).unwrap() < ov.find(&eleven).unwrap(), "{ov}");
        assert!(!ov.contains(&format!("{}/report.txt", crashes.join("10").display())), "{ov}");
        assert!(!ov.contains(&format!("{}/report.txt", crashes.join("9").display())), "{ov}");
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
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        global(&h, "R", h.service_table("review").unwrap());
        let text: String = eval(&h, r#"return R:run({ kind = "uncommitted" })"#).await;
        assert!(text.contains("staged, unstaged, and untracked"), "{text}");
        assert!(
            text.contains("+two") && text.contains("brand-new.txt") && text.contains("+untracked content"),
            "{text}"
        );
        let msgs: usize = eval(&h, "return #A:messages()").await;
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

/// changes:diffs() gives each turn its own change (before → the next turn's backup), not the
/// file's state now (SPEC §5.4.1: Ctrl+R and /diff by turn).
#[tokio::test]
async fn per_turn_diffs_show_each_turns_own_change() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "v1\n").unwrap();
        let h = env.host().no_session().build().await;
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
        let h = env.host().faux(json!([])).no_session().build().await;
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
