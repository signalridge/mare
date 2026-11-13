//! The status bar and the task widget.

use super::*;

#[cfg(target_os = "linux")]
#[tokio::test]
async fn revoking_a_session_gap_clears_the_partial_badge() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let cfg =
            json!({ "plugins": { "permissions": { "enabled": true, "network": true, "untrusted_preset": "auto" } } });
        let mut t = Term::in_env(env, json!([]), cfg, json!({ "no_session": true }), 120, 20).await;
        expose(&t.vt.host);
        global(&t.vt.host, "P", t.vt.host.service_table("permissions").unwrap());
        exec(
            &t.vt.host,
            r#"
          T:execute(nil, { id = "status-gap", name = "bash", arguments = { command = "printf ok" } }, {
            approve = function(_, _, v) return { decision = "allow_amend", amendment = v.amendment } end,
          })
        "#,
        )
        .await;
        assert!(
            tokio::time::timeout(Duration::from_secs(5), t.until("the accepted gap badge", |s| s.contains("PARTIAL")))
                .await
                .is_ok(),
            "{}",
            t.screen()
        );
        exec(&t.vt.host, r#"C:emit("permission/changed", { preset = "auto", partial = true })"#).await;
        assert!(
            tokio::time::timeout(
                Duration::from_secs(5),
                t.until("the revoked gap badge to clear", |s| !s.contains("PARTIAL"))
            )
            .await
            .is_ok(),
            "{}",
            t.screen()
        );
        exec(
            &t.vt.host,
            r#"
          T:execute(nil, { id = "status-gap-again", name = "bash", arguments = { command = "printf again" } }, {
            approve = function(_, _, v) return { decision = "allow_amend", amendment = v.amendment } end,
          })
        "#,
        )
        .await;
        assert!(
            tokio::time::timeout(Duration::from_secs(5), t.until("the gap badge again", |s| s.contains("PARTIAL")))
                .await
                .is_ok(),
            "{}",
            t.screen()
        );
        exec(&t.vt.host, r#"P:add_rules(C, { { argv = { "touch" }, decision = "forbidden" } })"#).await;
        assert!(
            tokio::time::timeout(
                Duration::from_secs(5),
                t.until("the rule change to clear the badge", |s| !s.contains("PARTIAL"))
            )
            .await
            .is_ok(),
            "{}",
            t.screen()
        );
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn a_background_task_shows_in_the_task_widget() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": {
                "command": "sleep 2", "run_in_background": true, "description": "nap two seconds" } }] },
            { "text": "started it" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "preset": "full-access" } } });
        let mut t = Term::with(script, cfg, 80, 20).await;
        t.submit("nap").await;
        t.until("the task widget", |s| s.contains("nap two seconds") || s.contains("sleep 2")).await;
    })
    .await
}

/// The statusline marks peer methods the session explicitly allows beyond the default set
/// (SPEC §5.11).
#[tokio::test]
async fn the_statusline_marks_explicitly_allowed_peer_methods() {
    local(async {
        let mut t = Term::with(json!([]), json!({ "peer": { "allow": ["prompt"] } }), 100, 20).await;
        t.until("the peer-allow segment", |s| s.contains("peer: prompt")).await;
    })
    .await
}

/// The statusline counts MCP servers that are still connecting, redrawn on the mcp plugin's
/// events; the segment goes away when none is.
#[tokio::test]
async fn the_statusline_shows_mcp_servers_that_are_connecting() {
    local(async {
        let mut t = Term::with(json!([]), json!({}), 120, 20).await;
        expose(&t.vt.host);
        global(&t.vt.host, "MCP", t.vt.host.service_table("mcp").unwrap());
        exec(
            &t.vt.host,
            r#"CONNECTING = 2
               MCP.status = function()
                 local servers = {}
                 for i = 1, 3 do servers[i] = { name = "s" .. i, state = i <= CONNECTING and "connecting" or "connected" } end
                 return { servers = servers, errors = {} }
               end
               C:emit("mcp/changed", { server = "s1" })"#,
        )
        .await;
        t.until("the segment", |s| s.contains("MCP connecting 2")).await;
        exec(&t.vt.host, r#"CONNECTING = 0 C:emit("mcp/ready", { server = "s1" })"#).await;
        t.until("the segment to go", |s| !s.contains("MCP connecting")).await;
    })
    .await
}

/// SPEC §5.5.1: within 10% of the compaction threshold (from the compact service) the context
/// segment says compaction is coming; below it the segment is only the gauge.
#[tokio::test]
async fn the_statusline_says_compaction_is_approaching() {
    local(async {
        let mut t = Term::with(json!([]), json!({}), 120, 20).await;
        expose(&t.vt.host);
        global(&t.vt.host, "LLM", t.vt.host.service_table("llm").unwrap());
        global(&t.vt.host, "USAGE", t.vt.host.service_table("usage").unwrap());
        global(&t.vt.host, "COMPACT", t.vt.host.service_table("compact").unwrap());
        exec(
            &t.vt.host,
            r#"USED = 50000
               LLM.current = function() return { id = "m", name = "m", context_window = 100000 } end
               USAGE.context_tokens = function() return USED end
               COMPACT.threshold = function() return 80000 end
               C:emit("usage/changed", {})"#,
        )
        .await;
        t.until("the gauge", |s| s.contains("50k/100k")).await;
        assert!(!t.screen().contains("compacts soon"), "{}", t.screen());
        exec(&t.vt.host, r#"USED = 75000 C:emit("usage/changed", {})"#).await;
        t.until("the hint", |s| s.contains("75k/100k") && s.contains("compacts soon")).await;
    })
    .await
}

/// A replacement compact service may omit its optional threshold in either layout.
#[tokio::test]
async fn optional_compact_threshold_keeps_the_statusline_visible() {
    local(async {
        for layout in ["classic", "codex"] {
            let cfg = json!({ "plugins": { "statusline": { "layout": layout } } });
            let mut t = Term::with(json!([]), cfg, 120, 20).await;
            expose(&t.vt.host);
            global(&t.vt.host, "LLM", t.vt.host.service_table("llm").unwrap());
            global(&t.vt.host, "USAGE", t.vt.host.service_table("usage").unwrap());
            global(&t.vt.host, "COMPACT", t.vt.host.service_table("compact").unwrap());
            exec(
                &t.vt.host,
                r#"
               LLM.current = function() return { id = "m", name = "model-check", context_window = 100000 } end
               USAGE.context_tokens = function() return 50000 end
               COMPACT.threshold = nil
               C:emit("usage/changed", {})"#,
            )
            .await;
            t.until("model and context without threshold", |s| {
                s.contains("model-check")
                    && if layout == "classic" { s.contains("50k/100k") } else { s.contains("50% context left") }
            })
            .await;
            assert!(!t.screen().contains("compacts soon"), "{}", t.screen());
            exec(&t.vt.host, r#"COMPACT.threshold = true C:emit("usage/changed", {})"#).await;
            t.until("invalid optional capability diagnostic", |s| s.contains("compact.threshold must be a function"))
                .await;
        }
    })
    .await
}

#[tokio::test]
async fn a_four_method_compact_replacement_preserves_the_statusline_after_a_reply() {
    local(async {
        let prepare = |env: &TestEnv| {
            let plugin = env.config_dir().join("plugins/replacement/init.lua");
            std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
            std::fs::write(
                plugin,
                r#"
                return { name = "compact-replacement", override = true, provide = { "compact" },
                  apply = function(ctx)
                    ctx:provide("compact", { run = function() return true end, abort = function() end,
                      register_stage = function() end, measure = function() return 0 end })
                  end }
            "#,
            )
            .unwrap();
        };
        let env = TestEnv::new().await;
        prepare(&env);
        let mut b = env
            .host()
            .user_plugins()
            .faux(json!([{ "text": "ACK" }]))
            .config(json!({ "logo": false, "plugins": { "permissions": { "enabled": true } } }));
        b.opts.mode = Mode::Tui;
        let vt = Vt::new(b.opts, 120, 20).await.unwrap();
        let mut t = Term { vt, parser: vt100::Parser::new(nz(20), nz(120), 2000), ended: 0, _env: env };
        t.step().await;
        expose(&t.vt.host);
        global(&t.vt.host, "K", t.vt.host.service_table("compact").unwrap());
        assert!(eval::<bool>(&t.vt.host, "return K.threshold == nil and type(K.measure) == 'function'").await);
        t.submit("hello").await;
        t.until("reply and context with replacement compact", |s| s.contains("ACK") && s.contains("/100k")).await;
        assert!(!t.screen().contains("compacts soon"), "{}", t.screen());
    })
    .await
}

/// A narrow status bar keeps the permission-mode badge whole and cuts the rest.
#[tokio::test]
async fn a_narrow_status_bar_keeps_the_mode_badge() {
    local(async {
        let mut t = Term::new(json!([]), 30, 12).await;
        t.until("the status bar", |s| s.contains("READ")).await;
        let s = t.screen();
        let last = s.lines().rfind(|l| !l.trim().is_empty()).unwrap_or_default();
        assert!(last.contains("READ"), "{s}");
        assert!(mare_shared::style::str_width(last.trim_end()) <= 30, "{s}");
    })
    .await
}

/// SPEC §6.8 status bar: changed-file count (and branch) from git, refreshed in the background.
#[tokio::test]
async fn the_status_bar_shows_changed_files_from_git() {
    local(async {
        let prepare = |env: &TestEnv| {
            let git = |args: &[&str]| {
                std::process::Command::new("git").args(args).current_dir(&env.cwd).output().map(|o| o.status.success())
            };
            if !git(&["init", "-q", "-b", "trunk"]).unwrap_or(false) {
                return;
            }
            std::fs::write(env.cwd.join("a.txt"), "a").unwrap();
            std::fs::write(env.cwd.join("b.txt"), "b").unwrap();
        };
        let mut t = Term::build(json!([]), json!({ "icons": "ascii" }), json!({}), 120, 16, prepare).await;
        if !t._env.cwd.join(".git").exists() {
            return; // no git here
        }
        t.until("the changed-file count", |s| s.contains("@ trunk") && s.contains("+- 2")).await;
    })
    .await
}

/// /statusline toggles a segment and remembers it: hiding the mode capsule removes READ/AUTO
/// from the status bar. The bar is the bottom row: the welcome notice above it also names the
/// permission mode and only fades after several seconds, so the whole screen can't be the judge.
#[tokio::test]
async fn statusline_picker_hides_a_segment_and_saves_it() {
    local(async {
        let capsule = |s: &str| {
            let bar = s.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("");
            bar.contains("READ") || bar.contains("AUTO")
        };
        let mut t = Term::new(json!([]), 90, 24).await;
        t.until("the mode capsule", capsule).await;
        t.submit("/statusline").await;
        t.until("the segment picker", |s| s.contains("[x] mode")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("mode unticked", |s| s.contains("[ ] mode")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the capsule gone", |s| !s.contains("[ ] mode") && !capsule(s)).await;
        let state = std::fs::read_to_string(t._env.home.path().join("state/state.json")).unwrap();
        assert!(state.contains("statusline_hidden") && state.contains("mode"), "{state}");
    })
    .await
}

/// A layout is data: the segments, their sides and order come from the config.
#[tokio::test]
async fn a_statusline_layout_from_config_is_honoured() {
    local(async {
        let look = json!({ "left": ["model"], "right": ["hints"], "drop": [], "hints": true });
        let cfg = json!({ "plugins": { "statusline": { "layout": look } } });
        let mut t = Term::with(json!([]), cfg, 120, 20).await;
        t.until("model left, hints right", |s| {
            s.lines().any(|l| {
                let (model, hint) = (l.find("Faux Echo"), l.find("for shortcuts"));
                model.zip(hint).is_some_and(|(m, h)| m < h)
            })
        })
        .await;
    })
    .await
}
