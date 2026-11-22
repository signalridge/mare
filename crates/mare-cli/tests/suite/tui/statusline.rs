//! The status bar and the task widget.

use super::*;

const SNAPSHOT_WAITING: &str =
    r#"return { name = "snapshot-target", inject = { "snapshot-missing" }, apply = function() end }"#;
const SNAPSHOT_RUNNING: &str = r#"return { name = "snapshot-target", apply = function() end }"#;

/// The status bar is the last rows of the screen; startup notices elsewhere are not the bar.
fn snapshot_warning(screen: &str) -> bool {
    screen.lines().rev().take(3).any(|line| line.contains("snapshot-target failed") || line.contains("startup error"))
}

async fn snapshot_statusline_term(waiting: bool, layout: &str) -> (Term, std::path::PathBuf) {
    let env = TestEnv::new().await;
    let plugin = env.config_dir().join("plugins/snapshot-target.lua");
    std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
    std::fs::write(&plugin, if waiting { SNAPSHOT_WAITING } else { SNAPSHOT_RUNNING }).unwrap();
    let mut b = env.host().user_plugins().faux(json!([])).no_session().config(json!({
        "logo": false, "plugins": { "onboarding": { "extras": false }, "statusline": { "layout": layout, "pr": false, "changed_files": false } }
    }));
    b.opts.mode = Mode::Tui;
    let owned = OwnedVt::new(env, b.opts, 160, 20).await;
    let mut t = Term { owned, parser: vt100::Parser::new(nz(20), nz(160), 2000), ended: 0 };
    t.step().await;
    expose(&t.vt.host);
    (t, plugin)
}

/// Count failure reads from the completion event on, excluding earlier events that may also redraw.
async fn watch_snapshot_completion(h: &mare_host::Host, event: &str) {
    exec(
        h,
        &format!(
            r#"local orig = mare.plugins.failures
               mare._snapshot_done_reads, mare._snapshot_in_done = 0, false
               mare.plugins.failures = function(...)
                 if mare._snapshot_in_done then mare._snapshot_done_reads = mare._snapshot_done_reads + 1 end
                 return orig(...)
               end
               -- from the completion event on (prepended: the statusline restarts during the reload,
               -- so its own listener is registered after this one); the test reads the count before
               -- it steps the terminal again
               C.cordis:on({event:?}, function() mare._snapshot_in_done = true end, true)"#
        ),
    )
    .await;
}

async fn snapshot_full_reload_statusline(waiting: bool) {
    for layout in ["classic", "codex"] {
        let (mut t, plugin) = snapshot_statusline_term(waiting, layout).await;
        assert_eq!(snapshot_warning(&t.screen()), waiting, "layout={layout}: {}", t.screen());
        watch_snapshot_completion(&t.vt.host, "reload/done").await;
        std::fs::write(plugin, if waiting { SNAPSHOT_RUNNING } else { SNAPSHOT_WAITING }).unwrap();
        t.vt.host.reload_all().await.unwrap();
        // the reads the statusline made from reload/done on, taken before this test's own read
        let reads: usize = eval(&t.vt.host, "return mare._snapshot_done_reads").await;
        let count: usize = eval(&t.vt.host, "return #mare.plugins.failures()").await;
        t.step().await;
        assert_eq!(count, usize::from(!waiting), "layout={layout}");
        assert!(reads > 0, "statusline did not redraw during reload/done: layout={layout}");
        assert_eq!(snapshot_warning(&t.screen()), !waiting, "layout={layout}: {}", t.screen());
    }
}

#[tokio::test]
async fn reload_snapshot_statusline_refreshes_when_a_full_reload_fixes_a_plugin() {
    local(snapshot_full_reload_statusline(true)).await;
}

#[tokio::test]
async fn reload_snapshot_statusline_refreshes_when_a_full_reload_breaks_a_plugin() {
    local(snapshot_full_reload_statusline(false)).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn default_fs_protect_gap_updates_the_partial_badge_with_the_preset() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let cfg =
            json!({ "plugins": { "permissions": { "enabled": true, "network": true, "untrusted_preset": "auto" } } });
        let mut t = Term::in_env(env, json!([]), cfg, json!({ "no_session": true }), 120, 20).await;
        expose(&t.vt.host);
        global(&t.vt.host, "P", t.vt.host.service_table("permissions").unwrap());
        assert!(
            tokio::time::timeout(
                Duration::from_secs(5),
                t.until("the default partial badge", |s| {
                    s.lines().any(|line| line.contains("ephemeral") && line.contains("PARTIAL"))
                })
            )
            .await
            .is_ok(),
            "{}",
            t.screen()
        );
        exec(&t.vt.host, r#"P:set("read-only")"#).await;
        assert!(
            tokio::time::timeout(
                Duration::from_secs(5),
                t.until("the read-only badge to clear", |s| {
                    !s.lines().any(|line| line.contains("ephemeral") && line.contains("PARTIAL"))
                })
            )
            .await
            .is_ok(),
            "{}",
            t.screen()
        );
        exec(&t.vt.host, r#"P:set("auto")"#).await;
        assert!(
            tokio::time::timeout(
                Duration::from_secs(5),
                t.until("the auto partial badge again", |s| {
                    s.lines().any(|line| line.contains("ephemeral") && line.contains("PARTIAL"))
                })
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
               MCP.list_servers = function()
                 local servers = {}
                 for i = 1, 3 do servers[i] = { name = "s" .. i, state = i <= CONNECTING and "connecting" or "connected" } end
                 return { data = servers, errors = {} }
               end
               C.cordis:get("bus"):emit("mcp/changed", { server = "s1" })"#,
        )
        .await;
        t.until("the segment", |s| s.contains("MCP connecting 2")).await;
        exec(&t.vt.host, r#"CONNECTING = 0 C.cordis:get("bus"):emit("mcp/ready", { server = "s1" })"#).await;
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
               C.cordis:get("bus"):emit("usage/changed", {})"#,
        )
        .await;
        t.until("the gauge", |s| s.contains("50k/100k")).await;
        assert!(!t.screen().contains("compacts soon"), "{}", t.screen());
        exec(&t.vt.host, r#"USED = 75000 C.cordis:get("bus"):emit("usage/changed", {})"#).await;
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
               -- no threshold reported (a mare.Service method cannot be removed from the instance)
               COMPACT.threshold = function() return nil end
               C.cordis:get("bus"):emit("usage/changed", {})"#,
            )
            .await;
            t.until("model and context without threshold", |s| {
                s.contains("model-check")
                    && if layout == "classic" { s.contains("50k/100k") } else { s.contains("50% context left") }
            })
            .await;
            assert!(!t.screen().contains("compacts soon"), "{}", t.screen());
            exec(&t.vt.host, r#"COMPACT.threshold = true C.cordis:get("bus"):emit("usage/changed", {})"#).await;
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
                return { name = "compact", override = true, provide = { "compact" },
                  apply = function(ctx)
                    require("mare_lib").service(ctx, "compact", { run = function() return { status = "compacted", tokens_before = 0, tokens_after = 0 } end, cancel = function() end,
                      register_stage = function() end, measure = function() return 0 end })
                  end }
            "#,
            )
            .unwrap();
        };
        let env = TestEnv::new().await;
        prepare(&env);
        let mut b = env
            .host().builtins(&["compact", "mcp", "usage"])
            .user_plugins()
            .faux(json!([{ "text": "ACK" }]))
            .config(json!({ "logo": false, "plugins": { "permissions": { "enabled": true }, "onboarding": { "extras": false } } }));
        b.opts.mode = Mode::Tui;
        let vt = OwnedVt::new(env, b.opts, 120, 20).await;
        let mut t = Term { owned: vt, parser: vt100::Parser::new(nz(20), nz(120), 2000), ended: 0 };
        t.step().await;
        expose(&t.vt.host);
        global(&t.vt.host, "K", t.vt.host.service_table("compact").unwrap());
        assert!(
            eval::<bool>(&t.vt.host, "return K.threshold == nil and require('mare_lib').callable(K.measure)").await
        );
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
        let label = if cfg!(windows) { "PARTIAL" } else { "READ" };
        let capsule = format!(" {label} ");
        t.until("the status bar", |s| {
            s.lines().rfind(|l| !l.trim().is_empty()).is_some_and(|bar| bar.contains(&capsule))
        })
        .await;
        let s = t.screen();
        let last = s.lines().rfind(|l| !l.trim().is_empty()).unwrap_or_default();
        assert!(last.contains(&capsule), "{s}");
        assert!(mare_shared::style::str_width(last.trim_end()) <= 30, "{s}");
    })
    .await
}

/// SPEC §6.8 status bar: changed-file count (and branch) from git, refreshed in the background.
#[tokio::test]
async fn the_status_bar_shows_changed_files_from_git() {
    local(async {
        let prepare = |env: &TestEnv| {
            let git = |args: &[&str]| fixture_git(&env.cwd).args(args).output().map(|o| o.status.success());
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

/// /statusline toggles a segment and remembers it: hiding removes the platform mode capsule
/// from the status bar. The bar is the bottom row: the welcome notice above it also names the
/// permission mode and only fades after several seconds, so the whole screen can't be the judge.
#[tokio::test]
async fn statusline_picker_hides_a_segment_and_saves_it() {
    local(async {
        let label = if cfg!(windows) { "PARTIAL" } else { "READ" };
        let expected = format!(" {label} ");
        let capsule = |s: &str| {
            let bar = s.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("");
            bar.contains(&expected)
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

/// V2 status registration surface (`mare.ui.status` / `mare.ui.status_redraw`): add, update in
/// place, left/right alignment, equal-order registration order, `keep`, redraw, early init.lua
/// registration before `ui` plugin, reload rollback, and owner dispose; `ui.Status` is removed.
#[tokio::test]
async fn status_single_surface_lifecycle_ordering_keep_and_reload() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            mare.setup { model = "faux/echo", logo = false, plugins = { onboarding = { extras = false }, statusline = { enabled = false } } }
            assert(mare.ui.Status == nil, "ui.Status must be deleted")
            mare._v2_rel = mare.ui.status("early_a", {
                align = "left", order = 10, keep = true,
                render = function() return mare.ui.Span("EARLY_KEEP") end,
            })
            mare.ui.status("early_b", {
                align = "left", order = 10,
                render = function() return mare.ui.Span("EARLY_SECOND") end,
            })
            mare._v2_tick = 1
            mare.ui.status("right_dyn", {
                align = "right", order = 5,
                render = function() return mare.ui.Span("R_" .. tostring(mare._v2_tick)) end,
            })
            "#,
        )
        .unwrap();
        let mut b = env.host().user_config(true).no_session();
        b.opts.mode = Mode::Tui;
        let vt = OwnedVt::new(env, b.opts, 100, 16).await;
        let mut t = Term { owned: vt, parser: vt100::Parser::new(nz(16), nz(100), 2000), ended: 0 };
        t.step().await;
        expose(&t.vt.host);

        t.until("initial early status segments", |s| {
            s.contains("EARLY_KEEP · EARLY_SECOND") && s.contains("R_1")
        })
        .await;

        // status_redraw(id) updates only the target dynamic segment; status_redraw() updates all.
        exec(&t.vt.host, r#"mare._v2_tick = 2; mare.ui.status_redraw("right_dyn")"#).await;
        t.until("targeted redraw", |s| s.contains("R_2")).await;

        // Releasing removes the segment.
        exec(&t.vt.host, r#"mare._v2_rel()"#).await;
        t.until("released segment gone", |s| !s.contains("EARLY_KEEP") && s.contains("EARLY_SECOND")).await;

        // Failed config reload preserves previously committed segments.
        let init_path = t._env.config_dir().join("init.lua");
        std::fs::write(
            &init_path,
            r#"
            mare.ui.status("rolled_back", { align = "left", order = 1, render = function() return "BAD" end })
            error("broken init")
            "#,
        )
        .unwrap();
        assert!(t.vt.host.reload_config().await.is_err());
        t.step().await;
        assert!(t.screen().contains("EARLY_SECOND") && !t.screen().contains("BAD"), "{}", t.screen());

        // Successful reload removes the prior round's config status registrations.
        std::fs::write(
            &init_path,
            r#"
            mare.setup { model = "faux/echo", logo = false, plugins = { onboarding = { extras = false }, statusline = { enabled = false } } }
            mare.ui.status("after_reload", { align = "left", order = 1, keep = true, render = function() return mare.ui.Span("AFTER_OK") end })
            "#,
        )
        .unwrap();
        t.vt.host.reload_config().await.unwrap();
        t.until("reload replaced config status", |s| s.contains("AFTER_OK") && !s.contains("EARLY_SECOND")).await;

        // Owner isolation via `ctx.ui:status`: second caller cannot steal an owned id, stale release
        // cannot clear a newer handle, and unloading the owning plugin removes its segment.
        let plugins_dir = t._env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(
            plugins_dir.join("owner_a.lua"),
            r#"return { name = "owner-a", inject = { "ui" }, apply = function(ctx)
                local rel1 = ctx.ui:status("owned_seg", { align = "left", order = 20, render = function() return "SEG_A1" end })
                local rel2 = ctx.ui:status("owned_seg", { align = "left", order = 20, render = function() return "SEG_A2" end })
                assert(type(rel2) == "function")
                -- Calling stale rel1 after replacement must not clear rel2's segment.
                rel1()
            end }"#,
        )
        .unwrap();
        std::fs::write(
            plugins_dir.join("owner_b.lua"),
            r#"return { name = "owner-b", inject = { "ui" }, apply = function(ctx)
                local ok = pcall(function()
                    ctx.ui:status("owned_seg", { align = "left", order = 20, render = function() return "SEG_B" end })
                end)
                ctx.ui:status("owner_b_ok", { align = "right", order = 99, render = function()
                    return (not ok) and "B_DENIED" or "B_STOLE"
                end })
            end }"#,
        )
        .unwrap();
        std::fs::write(
            &init_path,
            r#"mare.setup { model = "faux/echo", logo = false, plugins = { onboarding = { extras = false }, statusline = { enabled = false } } }"#,
        )
        .unwrap();
        t.vt.host.reload_all().await.unwrap();
        t.until("owner-a kept SEG_A2 and owner-b denied", |s| s.contains("SEG_A2") && s.contains("B_DENIED")).await;
        assert!(eval::<bool>(&t.vt.host, r#"
            local b = assert(C.cordis:get("ui"))
            local c_other = { name = "other-plugin", effect = function() end }
            local ok = pcall(function() b:status(c_other, "owned_seg", { render = function() return "STEAL" end }) end)
            return not ok
        "#).await, "cross-caller status takeover must be refused");

        std::fs::remove_file(plugins_dir.join("owner_a.lua")).unwrap();
        std::fs::remove_file(plugins_dir.join("owner_b.lua")).unwrap();
        t.vt.host.reload_all().await.unwrap();
        t.until("unloaded owner segment removed", |s| !s.contains("SEG_A2")).await;
    })
    .await
}

#[tokio::test]
async fn status_nil_first_render_keeps_registration_order_when_shown() {
    local(async {
        let cfg = json!({"plugins": {"statusline": {"enabled": false}}});
        let mut t = Term::with(json!([]), cfg, 100, 16).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(
            &t.vt.host,
            r#"mare.g.show_first = false
            mare.ui.status("nil_first", {align = "left", order = 10,
              render = function() if mare.g.show_first then return "FIRST_SEGMENT" end end})
            mare.ui.status("shown_second", {align = "left", order = 10,
              render = function() return "SECOND_SEGMENT" end})"#,
        )
        .await;
        t.until("second segment visible", |s| s.contains("SECOND_SEGMENT")).await;
        assert!(!t.screen().contains("FIRST_SEGMENT"));
        exec(&t.vt.host, r#"mare.g.show_first = true; mare.ui.status_redraw("nil_first")"#).await;
        t.until("first segment visible", |s| s.contains("FIRST_SEGMENT") && s.contains("SECOND_SEGMENT")).await;
        let screen = t.screen();
        let bar = screen.lines().rfind(|l| !l.trim().is_empty()).unwrap_or_default();
        let first = bar.find("FIRST_SEGMENT").expect("first segment on status bar");
        let second = bar.find("SECOND_SEGMENT").expect("second segment on status bar");
        assert!(first < second, "nil-first registration must retain its original order: {bar}");
    })
    .await
}

#[tokio::test]
async fn status_invalid_registration_does_not_claim_another_callers_id() {
    local(async {
        let cfg = json!({"plugins": {"statusline": {"enabled": false}}});
        let mut t = Term::with(json!([]), cfg, 100, 16).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"BAD_READY = false
            BAD_STATUS_PLUGIN = C.cordis:plugin({name = "bad-status-owner", inject = {"ui"}, apply = function(ctx)
              BAD_REJECTED = not pcall(function() ctx.ui:status("invalid_then_valid", {render = "not-a-fn"}) end)
              BAD_READY = true
            end})"#,
        )
        .await;
        t.until_vt("invalid registration attempted", |t| {
            futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return BAD_READY")).unwrap_or(false)
        })
        .await;
        assert!(eval::<bool>(&t.vt.host, "return BAD_REJECTED").await);
        exec(
            &t.vt.host,
            r#"GOOD_READY = false
            GOOD_STATUS_PLUGIN = C.cordis:plugin({name = "good-status-owner", inject = {"ui"}, apply = function(ctx)
              GOOD_REGISTERED = pcall(function()
                ctx.ui:status("invalid_then_valid", {align = "left", order = 10,
                  render = function() return "VALID_AFTER_INVALID" end})
              end)
              GOOD_READY = true
            end})"#,
        )
        .await;
        t.until_vt("valid registration attempted", |t| {
            futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return GOOD_READY")).unwrap_or(false)
        })
        .await;
        assert!(
            eval::<bool>(&t.vt.host, "return GOOD_REGISTERED").await,
            "invalid registration must not reserve the id for its caller"
        );
        t.until("valid owner's segment", |s| s.contains("VALID_AFTER_INVALID")).await;
        exec(&t.vt.host, "GOOD_STATUS_PLUGIN:dispose(); BAD_STATUS_PLUGIN:dispose()").await;
        t.until("valid owner's segment removed", |s| !s.contains("VALID_AFTER_INVALID")).await;
    })
    .await
}

/// M9-U8 must-fix #1: `command_replaces = true` suppresses built-in `left`/`right` segments on
/// both default (`combined`) and explicit `layout = "classic"` configurations.
#[tokio::test]
async fn command_replaces_true_hides_builtin_bars() {
    local(async {
        for (layout_cfg, replaces) in [("nil", true), (r#""classic""#, true), ("nil", false), (r#""classic""#, false)] {
            let env = TestEnv::new().await;
            std::fs::create_dir_all(env.config_dir()).unwrap();
            std::fs::write(
                env.config_dir().join("init.lua"),
                format!(
                    r#"
                    mare.setup {{
                        model = "faux/echo",
                        logo = false,
                        plugins = {{
                            onboarding = {{ extras = false }},
                            statusline = {{
                                layout = {layout_cfg},
                                command = "printf 'EXT_ONLY_BAR'",
                                command_replaces = {replaces},
                            }},
                        }},
                    }}
                    "#
                ),
            )
            .unwrap();
            let mut b = env.host().user_config(true).no_session();
            b.opts.mode = Mode::Tui;
            let vt = OwnedVt::new(env, b.opts, 100, 16).await;
            let mut t = Term { owned: vt, parser: vt100::Parser::new(nz(16), nz(100), 2000), ended: 0 };
            t.until_vt("startup", |t| !t.vt.starting()).await;
            t.until("external status bar", |s| {
                let bar = s.lines().rfind(|l| !l.trim().is_empty()).unwrap_or_default();
                bar.contains("EXT_ONLY_BAR") && (replaces || bar.contains("Faux Echo"))
            })
            .await;
            let screen = t.screen();
            let bar = screen.lines().rfind(|l| !l.trim().is_empty()).unwrap_or_default();
            assert!(bar.contains("EXT_ONLY_BAR"), "missing external status on layout={layout_cfg}: {bar}");
            if replaces {
                for builtin in ["Faux Echo", "ephemeral", "READ", "PARTIAL", "FULL", "for shortcuts"] {
                    assert!(!bar.contains(builtin), "built-in {builtin} leaked on layout={layout_cfg}: {bar}");
                }
            } else {
                assert!(bar.contains("Faux Echo"), "built-in status must remain on layout={layout_cfg}: {bar}");
            }
        }
    })
    .await
}
