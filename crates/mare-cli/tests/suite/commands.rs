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
               CM:register(C, "probe", { availability = "idle", run = function(a) GOT[#GOT + 1] = "[" .. a .. "]" end })"#,
        )
        .await;
        exec(&h, r#"CM:run(nil, "/probe   two words  \n")"#).await;
        let got: String = eval(&h, "return table.concat(GOT, ',')").await;
        assert_eq!(got, "[two words]", "surrounding blanks are gone, inner ones stay");
        // a bad availability is refused at registration
        let err: String =
            eval(&h, r#"local ok, e = pcall(CM.register, CM, C, "bad", { availability = "x", run = print }) return tostring(e)"#)
                .await;
        assert!(err.contains("availability"), "{err}");
        // while a turn runs: refused with a notice; afterwards it runs
        exec(&h, r#"C:spawn(function() A:prompt(nil, "hi") end)"#).await;
        wait_until(WAIT_SECS, "the turn to start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return A:busy(nil)").await }
        })
        .await;
        exec(&h, r#"CM:run(nil, "/probe now")"#).await;
        assert!(notices(&h).await.contains("isn't available while a turn is running"));
        let n: usize = eval(&h, "return #GOT").await;
        assert_eq!(n, 1, "not run during the turn");
        // /effort is an alias now: hidden from the list, runs /thinking
        let listed: bool =
            eval(&h, r#"for _, d in ipairs(CM:list(nil)) do if d.name == "effort" then return true end end return false"#)
                .await;
        assert!(!listed, "/effort is an alias, not a listed command");
        let alias: String = eval(&h, r#"return CM:get(nil, "effort").alias_of"#).await;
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
            exec(&h, &format!("N = {{}} CM:run(nil, {cmd:?})")).await;
            let name = cmd.trim_start_matches('/').split(' ').next().unwrap();
            assert_eq!(
                notices(&h).await,
                format!("/{name} isn't available without a saved session (--no-session)"),
                "{cmd}"
            );
        }
        // the session service refuses a load on its own (pickers, plugins calling it directly)
        let err: String =
            eval(&h, &format!("local ok, e = pcall(S.load, S, nil, {:?}) return tostring(e)", path.to_str().unwrap())).await;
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
               CM:register(C, "mainonly", { availability = "main", run = function() GOT = GOT + 1 end })
               CM:register(C, "both", { availability = { "idle", "main" }, run = function() GOT = GOT + 1 end })
               N = {} CM:run(nil, "/mainonly") CM:run(nil, "/both")
               local mode = mare.mode
               mare.mode = "child"
               CM:run(nil, "/mainonly") CM:run(nil, "/both") CM:run(nil, "/resume")
               mare.mode = mode"#,
        )
        .await;
        assert_eq!(eval::<i64>(&h, "return GOT").await, 2, "ran outside the child only");
        let n = notices(&h).await;
        assert!(n.contains("/mainonly isn't available in a child agent") && n.contains("/resume isn't available in a child agent"), "{n}");
        // a bad list entry is refused at registration
        let err: String =
            eval(&h, r#"local ok, e = pcall(CM.register, CM, C, "bad", { availability = { "idle", "x" }, run = print }) return tostring(e)"#)
                .await;
        assert!(err.contains("availability"), "{err}");
        h.shutdown().await;
        assert_eq!(std::fs::read(&path).unwrap(), before, "the session file is byte-identical");
        assert!(!std::path::Path::new(&format!("{}.lock", path.display())).exists());

        // -c under --no-session: an error, the file untouched
        let h = env.host().faux(json!([])).args(json!({ "no_session": true, "continue": true })).build().await;
        expose(&h);
        let err: String = eval(&h, "return S:info(nil).resume_error or ''").await;
        assert!(err.contains("--no-session"), "{err}");
        h.shutdown().await;
        assert_eq!(std::fs::read(&path).unwrap(), before, "-c --no-session leaves the file alone");

        // a persistence fault: the session commands wait until the writes recover
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"A.persist_error = function() return "disk full" end N = {} CM:run(nil, "/label x")"#).await;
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
        exec(&h, r#"CM:run(nil, "/effort  XHIGH ")"#).await;
        let eff: String = eval(&h, "return L:raw_effort(nil)").await;
        assert_eq!(eff, "high");
        let n = notices(&h).await;
        assert!(n.contains("doesn't support effort xhigh") && n.contains("using high"), "{n}");
        exec(&h, r#"CM:run(nil, "/thinking banana")"#).await;
        assert!(notices(&h).await.contains("unknown effort \"banana\""));
        // remembered for faux/echo; another model without reasoning; back on echo it returns
        exec(&h, r#"CM:run(nil, "/thinking low")"#).await;
        let saved: String = eval(&h, r#"return mare.state.read().model_params["faux/echo"].effort"#).await;
        assert_eq!(saved, "low");
        exec(&h, r#"L:set_effort(nil, "medium", { save = false }) L:set_model(nil, "faux/echo2") L:set_model(nil, "faux/echo")"#)
            .await;
        let eff: String = eval(&h, "return L:raw_effort(nil)").await;
        assert_eq!(eff, "medium", "the session selection stays with faux/echo");
        // a model without reasoning effort: /thinking says so instead of setting anything
        exec(&h, r#"L:set_model(nil, "faux/echo2") CM:run(nil, "/thinking high")"#).await;
        assert!(notices(&h).await.contains("has no reasoning effort"));
        // --session doesn't touch state.json
        exec(&h, r#"L:set_model(nil, "faux/echo") CM:run(nil, "/thinking --session high")"#).await;
        let (eff, saved): (String, String) =
            eval(&h, r#"return L:raw_effort(nil), mare.state.read().model_params["faux/echo"].effort"#).await;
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
        exec(&h, r#"mare.ui.select = function(o) SEL = o return nil end CM:run(nil, "/model")"#).await;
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
        exec(&h, r#"CM:run(nil, "/effort high")"#).await;
        let saved: String = eval(&h, r#"return mare.state.read().model_params["faux/echo"].effort"#).await;
        assert_eq!(saved, "high");
        exec(&h, r#"L:set_model(nil, "faux/echo2") CM:run(nil, "/effort high") CM:run(nil, "/thinking")"#).await;
        let n = notices(&h).await;
        assert_eq!(n.matches("faux/echo2 has no effort parameter; its parameters: thinking").count(), 2, "{n}");
        // a session effort the model doesn't offer: clamped per request, and /profile says so
        exec(
            &h,
            r#"L:set_model(nil, "faux/echo") L:set_effort(nil, "xhigh", { save = false })
               L:complete(nil, { messages = { { role = "user", content = { { type = "text", text = "hi" } } } } })
               CM:run(nil, "/profile")"#,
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
            eval(&h, "local t = U:totals(nil) return t.input, t.output, t.requests").await;
        assert_eq!((input, output, req), (4000, 500, 2), "-c recounts the session");
        h.shutdown().await;

        let h = env.host().faux(json!([{ "text": "fresh" }])).build().await;
        expose(&h);
        global(&h, "U", h.service_table("usage").unwrap());
        h.prompt("hello", json!({})).await.unwrap();
        let before: u64 = eval(&h, "return U:totals(nil).requests").await;
        assert_eq!(before, 1);
        // in-process resume: the other session's numbers, without this one's
        global(&h, "P", path.to_string_lossy().to_string());
        exec(&h, "S:load(nil, P)").await;
        let (input, req): (u64, u64) = eval(&h, "local t = U:totals(nil) return t.input, t.requests").await;
        assert_eq!((input, req), (4000, 2), "nothing carried over from the session before");
        // a compaction summary request reported by llm counts (outside the conversation)
        exec(&h, r#"C:emit("llm/usage", { usage = { input = 50, output = 5 }, model = "faux/echo", purpose = "compact" })"#)
            .await;
        let (input, side): (u64, u64) = eval(&h, "local t = U:totals(nil) return t.input, t.side_requests").await;
        assert_eq!((input, side), (4050, 1));
        // a new session starts at 0
        exec(&h, "S:new(nil)").await;
        let req: u64 = eval(&h, "return U:totals(nil).requests").await;
        assert_eq!(req, 0);
        // subscription-only: not "$0.0000"
        exec(
            &h,
            r#"C:emit("agent/message", { message = { role = "assistant", provider = "openai", model = "x",
                 subscription = true, usage = { input = 10, output = 1 } } })"#,
        )
        .await;
        let text: String = eval(&h, "return U:cost_text(nil)").await;
        assert_eq!(text, "subscription, not billed");
        // quota windows from the rate-limit headers
        exec(
            &h,
            r#"C:emit("llm/rate-limits", { provider = "openai", limits = {
                 primary = { used_percent = 42, window_minutes = 300 },
                 secondary = { used_percent = 95, window_minutes = 10080 } } })"#,
        )
        .await;
        let q: String = eval(
            &h,
            r#"local out = {} for _, l in ipairs(U:quota_lines(nil)) do out[#out + 1] = l.text .. (l.warning and " !" or "") end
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
            r#"A:set_messages(nil, {
                 { role = "user", compaction = true, summary = "s",
                   content = { { type = "text", text = string.rep("summary ", 500) } } },
                 { role = "user", content = { { type = "text", text = "question" } } } })"#,
        )
        .await;
        let (summary, free, total): (i64, i64, i64) =
            eval(&h, r#"local b = CM:get(nil, "context").run("") return b.summary, b.free, b.total"#).await;
        assert!(summary >= 900, "the summary has its own row: {summary}");
        assert_eq!(free, 100_000 - total, "faux/echo's window is 100k");
        let ov = last_overlay(&h).await;
        for row in ["Compaction summary", "Free space", "Total", "/context all"] {
            assert!(ov.contains(row), "{row}: {ov}");
        }
        // /context all: per tool definition and instruction file
        exec(&h, r#"CM:run(nil, "/context all")"#).await;
        let ov = last_overlay(&h).await;
        assert!(ov.contains("Tool definitions") && ov.contains("Largest messages") && ov.contains("read"), "{ov}");
        // over the window: a warning row
        exec(
            &h,
            r#"A:set_messages(nil, { { role = "user", content = { { type = "text", text = string.rep("x", 480000) } } } })"#,
        )
        .await;
        let over: i64 = eval(&h, r#"return CM:get(nil, "context").run("").over"#).await;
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
            r#"C:emit("llm/rate-limits", { provider = "openai", limits = { primary = { used_percent = 10, window_minutes = 300 } } })
               CM:run(nil, "/status")"#,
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
        // an empty result passes the array result guard (the schema gives an empty table its shape)
        let empty: bool = eval(&h, r#"return next(C:service("usage"):quota_lines(C)) == nil"#).await;
        assert!(empty);
        exec(&h, r#"CM:run(nil, "/status")"#).await;
        let ov = last_overlay(&h).await;
        assert!(ov.contains("tokens") && !ov.contains("rate limits"), "{ov}");
        assert!(!notices(&h).await.contains("invalid_result"));
        exec(
            &h,
            r#"C:emit("llm/rate-limits", { provider = "openai", limits = { primary = { used_percent = 10, window_minutes = 300 } } })
               CM:run(nil, "/status")"#,
        )
        .await;
        let ov = last_overlay(&h).await;
        assert!(ov.contains("rate limits") && ov.contains("openai 5h"), "{ov}");
        h.shutdown().await;
    })
    .await
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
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
        let text: String = eval(&h, r#"return R:run(nil, { kind = "uncommitted" })"#).await;
        assert!(text.contains("staged, unstaged, and untracked"), "{text}");
        assert!(
            text.contains("+two") && text.contains("brand-new.txt") && text.contains("+untracked content"),
            "{text}"
        );
        let msgs: usize = eval(&h, "return #A:messages(nil)").await;
        assert_eq!(msgs, 0, "the review isn't added to the conversation");
        let head =
            std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&env.cwd).output().unwrap();
        let sha = String::from_utf8_lossy(&head.stdout).trim().to_string();
        global(&h, "SHA", sha[..10].to_string());
        let text: String = eval(&h, r#"return R:run(nil, { kind = "commit", sha = SHA })"#).await;
        assert!(text.contains(&sha) && text.contains("first commit") && text.contains("+one"), "{text}");
        // nothing to review / a bad commit: an error, no session
        let err: String = eval(&h, r#"local _, e = R:run(nil, { kind = "commit", sha = "nope" }) return e"#).await;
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
        exec(&h, "T:execute(nil, R, {})").await;
        global(&h, "W", call("w1", "write", json!({ "path": "a.txt", "content": "v2\n" })));
        exec(&h, "T:execute(nil, W, {})").await;
        exec(&h, r#"mare.snapshot.begin_turn("t2")"#).await;
        global(&h, "W", call("w2", "write", json!({ "path": "a.txt", "content": "v3\n" })));
        exec(&h, "T:execute(nil, W, {})").await;
        let (o1, n1, o2, n2): (String, String, String, String) = eval(
            &h,
            r#"local d = CH:diffs(nil)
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
        std::fs::create_dir_all(env.cwd.join(".git")).unwrap();
        std::fs::write(env.cwd.join("AGENTS.md"), "# Rules\n- old").unwrap();
        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"CM:run(nil, "/memory add   use tabs \n")"#).await;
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
