//! Startup budget guard for all built-in plugins: verifies that each built-in's `apply` runs
//! synchronously and stays within its registered `require` module cap.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU16;

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;
use serde_json::json;

use crate::common::*;
use crate::suite::tui::{OwnedVt, pump_until};

/// Maximum number of Lua modules each built-in plugin may `require` during `apply`.
///
/// Entries reflect current behavior and may only tighten over time; every built-in plugin must be
/// listed here so new eager imports cannot slip in unnoticed.
const BUILTIN_APPLY_REQUIRE_CAPS: &[(&str, u32)] = &[
    ("agent", 8),
    ("agent-approvals", 1),
    ("agents", 3),
    ("approval-review-model", 0),
    ("approvals", 0),
    ("cells", 2),
    ("changes", 0),
    ("commands", 4),
    ("compact", 1),
    ("context", 6),
    ("conversations", 2),
    ("copy", 0),
    ("environments", 0),
    ("exit", 0),
    ("file-ref", 0),
    ("fs", 0),
    ("images", 0),
    ("jobs", 6),
    ("keymap-default", 0),
    ("llm", 9),
    ("locale-default", 3),
    ("lua-console", 0),
    ("mcp", 7),
    ("message", 0),
    ("notify", 0),
    ("onboarding", 0),
    ("permissions", 9),
    ("plugins", 1),
    ("proc", 0),
    ("profile", 0),
    ("provider-anthropic", 0),
    ("provider-google", 0),
    ("provider-openai", 2),
    ("provider-openai-compat", 2),
    ("provider-opencode-go", 1),
    ("query", 0),
    ("query-disk", 0),
    ("repeat-guard", 0),
    ("review", 0),
    ("session", 6),
    ("shell-mode", 0),
    ("spill", 0),
    ("status", 0),
    ("statusline", 0),
    ("subagent", 8),
    ("tasks", 2),
    ("terminal", 0),
    ("theme-default", 4),
    ("tools", 7),
    ("tools-apply-patch", 0),
    ("ui", 4),
    ("update-check", 0),
    ("usage", 0),
    ("user-config", 0),
    ("web", 2),
    ("web-fetch-http", 0),
    ("webserver", 0),
];

#[cfg(any(debug_assertions, feature = "faux"))]
const OPTIONAL_FAUX_CAP: Option<(&str, u32)> = Some(("provider-faux", 0));
#[cfg(not(any(debug_assertions, feature = "faux")))]
const OPTIONAL_FAUX_CAP: Option<(&str, u32)> = None;

/// Built-in plugins whose `apply` still yields at runtime through indirect disk I/O in submodules.
///
/// Relationship with the static lint (`scripts/lua_api_apply_sync.py`):
/// - `_BUILTIN_APPLY_YIELD_EXCEPTIONS` tracks direct or intra-file helper yields in plugin entry
///   files.
/// - `DEFERRED_IO_BUILTINS` tracks cross-module runtime yields observed during actual boot.
///
/// Both lists are strictly shrinking ratchet guards and are now empty (0 static exceptions and 0
/// runtime yields across all 54 built-in plugins).
const DEFERRED_IO_BUILTINS: &[&str] = &[];

fn parse_builtin_apply_entry(label: &str) -> Option<(String, bool, u32)> {
    let rest = label.strip_prefix("plugin ")?;
    let (name, tail) = rest.split_once(" (builtin) [")?;
    let inner = tail.strip_suffix(']')?;
    let (mode, req_part) = inner.split_once(", req=")?;
    let yielded = match mode {
        "sync" => false,
        "yielded" => true,
        _ => return None,
    };
    let reqs = req_part.parse::<u32>().ok()?;
    Some((name.to_string(), yielded, reqs))
}

#[tokio::test]
async fn all_builtin_plugins_apply_synchronously_within_require_caps() {
    local(async {
        let env = TestEnv::new().await;
        mare_shared::profile::enable_startup_profile();
        let before = mare_shared::profile::entries().len();
        let h = Host::new(HostOptions {
            cwd: env.cwd.clone(),
            mode: Mode::Print,
            config: json!({ "locale": "en" }),
            load_init: false,
            project_trusted: false,
            args: json!({ "no_session": true }),
            no_user_plugins: true,
        })
        .await
        .unwrap();

        let builtins: BTreeSet<String> = h
            .kernel
            .plugin_status()
            .into_iter()
            .filter(|(_, origin, _)| origin == "builtin")
            .map(|(name, _, _)| name)
            .collect();

        let mut observed: BTreeMap<String, (bool, u32)> = BTreeMap::new();
        for entry in mare_shared::profile::entries().into_iter().skip(before) {
            if let Some((name, yielded, reqs)) = parse_builtin_apply_entry(&entry.label) {
                observed.insert(name, (yielded, reqs));
            }
        }

        h.shutdown().await;

        let mut caps: BTreeMap<&str, u32> = BUILTIN_APPLY_REQUIRE_CAPS.iter().copied().collect();
        if let Some((name, cap)) = OPTIONAL_FAUX_CAP {
            caps.insert(name, cap);
        }
        let deferred: BTreeSet<&str> = DEFERRED_IO_BUILTINS.iter().copied().collect();

        let mut violations = Vec::new();
        for name in &builtins {
            if !observed.contains_key(name) {
                violations.push(format!("{name}: missing startup apply measurement"));
            }
            if !caps.contains_key(name.as_str()) {
                violations.push(format!("{name}: missing entry in BUILTIN_APPLY_REQUIRE_CAPS"));
            }
        }
        for &name in caps.keys() {
            if !builtins.contains(name) {
                violations.push(format!("{name}: stale entry in BUILTIN_APPLY_REQUIRE_CAPS (not a built-in)"));
            }
        }
        for (name, &(yielded, reqs)) in &observed {
            if let Some(&cap) = caps.get(name.as_str())
                && reqs > cap
            {
                violations.push(format!("{name}: required {reqs} module(s) during apply, exceeding cap {cap}"));
            }
            if yielded && !deferred.contains(name.as_str()) {
                violations.push(format!("{name}: apply yielded unexpectedly (must complete synchronously)"));
            }
            if !yielded && deferred.contains(name.as_str()) {
                violations.push(format!("{name}: apply is now synchronous; remove it from DEFERRED_IO_BUILTINS"));
            }
        }

        // Guard against measuring only `package.loaded` while missing owner-partitioned plugin modules.
        let total_reqs: u32 = observed.values().map(|(_, reqs)| *reqs).sum();
        assert!(
            total_reqs > 0,
            "expected built-in apply measurements to count loaded plugin modules (got total_reqs=0)"
        );
        let observed_summary: Vec<String> = observed
            .iter()
            .map(|(n, (y, r))| format!("    ({n:?}, {r}), // {}", if *y { "yielded" } else { "sync" }))
            .collect();
        assert!(
            violations.is_empty(),
            "built-in plugin apply budget violations:\n{}\n\nobserved ({} built-ins):\n{}",
            violations.join("\n"),
            observed.len(),
            observed_summary.join("\n")
        );
    })
    .await;
}

fn snapshot_vt_cells(screen: &vt100::Screen) -> Vec<(String, vt100::Color, vt100::Color, bool, bool, bool, bool)> {
    let (rows, cols) = screen.size();
    let mut out = Vec::with_capacity((rows.get() as usize) * (cols.get() as usize));
    for r in 0..rows.get() {
        for c in 0..cols.get() {
            let cell = screen.cell(r, c).unwrap();
            out.push((
                cell.contents().to_owned(),
                cell.fgcolor(),
                cell.bgcolor(),
                cell.bold(),
                cell.italic(),
                cell.underline(),
                cell.inverse(),
            ));
        }
    }
    out
}

fn write_populated_builtin_fixtures(env: &TestEnv) {
    let state_dir = env.home.path().join("state");
    let config_dir = env.config_dir();
    std::fs::create_dir_all(state_dir.join("mcp-tools")).unwrap();
    std::fs::create_dir_all(config_dir.join("themes")).unwrap();
    std::fs::create_dir_all(env.cwd.join(".mare/agents")).unwrap();

    std::fs::write(
        state_dir.join("permissions.json"),
        json!({
            "version": 1,
            "rules": [{ "tool": "pop_custom_tool", "decision": "forbidden" }]
        })
        .to_string(),
    )
    .unwrap();

    std::fs::write(
        config_dir.join("themes/pop-custom.lua"),
        "return { base = 'dark', palette = { accent = '#abcdef' } }\n",
    )
    .unwrap();
    std::fs::write(
        config_dir.join("themes/unused-pop.lua"),
        "return { base = 'dark', styles = { MareAccent = { fg = '#654321' } } }\n",
    )
    .unwrap();

    std::fs::write(
        env.cwd.join(".mare/agents/pop-agent.md"),
        "---\nname: pop-agent\ndescription: Populated subagent fixture\nwhen_to_use: Populated budget test\n---\nPopulated agent body.\n",
    )
    .unwrap();

    std::fs::write(
        env.cwd.join(".mcp.json"),
        json!({
            "mcpServers": {
                "pop-mcp": { "command": "true", "tier": "deferred" }
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        state_dir.join("mcp-tools/pop-mcp.json"),
        json!({
            "version": 2,
            "tools": [{
                "name": "cached_pop",
                "description": "Cached populated tool",
                "inputSchema": { "type": "object", "properties": {} }
            }]
        })
        .to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn populated_builtin_plugins_apply_synchronously_and_consume_fixtures() {
    local(async {
        let env = TestEnv::new().await;
        write_populated_builtin_fixtures(&env);

        mare_shared::profile::enable_startup_profile();
        let before = mare_shared::profile::entries().len();
        let h = Host::new(HostOptions {
            cwd: env.cwd.clone(),
            mode: Mode::Print,
            config: json!({
                "flavor": "pop-custom",
                "plugins": {
                    "permissions": { "enabled": true, "preset": "read-only" }
                }
            }),
            load_init: false,
            project_trusted: true,
            args: json!({ "no_session": true, "approve_mcps": true }),
            no_user_plugins: false,
        })
        .await
        .unwrap();

        let mut yielded_builtins = Vec::new();
        for entry in mare_shared::profile::entries().into_iter().skip(before) {
            if let Some((name, yielded, _reqs)) = parse_builtin_apply_entry(&entry.label)
                && yielded
            {
                yielded_builtins.push(name);
            }
        }
        assert!(
            yielded_builtins.is_empty(),
            "populated fixtures must not cause any built-in apply() to yield: {yielded_builtins:?}"
        );

        expose(&h);
        let (perm_decision, sub_desc, mcp_servers, has_cached_tool, active_theme, accent_fg): (
            String,
            String,
            Vec<String>,
            bool,
            String,
            String,
        ) = eval(
            &h,
            r#"
            local v = C.cordis:get("policy"):decide("tool/before", { { id = "c1", name = "pop_custom_tool", arguments = {} } })
            local sub_desc = ""
            for _, t in ipairs(C.cordis:get("subagent"):list_types().data) do
                if t.name == "pop-agent" then
                    sub_desc = tostring(t.description or "")
                    break
                end
            end
            local srvs = C.cordis:get("mcp"):list_servers().data
            local names = {}
            for _, s in ipairs(srvs) do
                names[#names + 1] = s.name
            end
            local has_tool = T:get("mcp__pop-mcp__cached_pop") ~= nil
            local theme_info = C.cordis:get("theme"):get()
            local accent = mare.ui.style("MareAccent")
            return tostring(v.decision),
                sub_desc,
                names,
                has_tool,
                tostring(theme_info.active or ""),
                tostring(accent and accent.fg or "")
            "#,
        )
        .await;
        assert_eq!(perm_decision, "deny", "populated permissions.json rule must enforce deny on first vote");
        assert_eq!(sub_desc, "Populated subagent fixture", "populated .mare/agents/pop-agent.md must be discovered");
        assert_eq!(mcp_servers, vec!["pop-mcp"], "populated .mcp.json server must be loaded");
        assert!(has_cached_tool, "populated mcp-tools/pop-mcp.json cached tool must register cleanly");
        assert_eq!(active_theme, "pop-custom");
        assert_eq!(accent_fg.to_lowercase(), "#abcdef");

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn custom_theme_applies_by_first_tui_frame_without_sync_dir_scan() {
    crate::suite::tui::local(async {
        let env = TestEnv::new().await;
        write_populated_builtin_fixtures(&env);

        mare_shared::profile::enable_startup_profile();
        let before = mare_shared::profile::entries().len();
        let mut opts = env
            .host()
            .faux(json!([]))
            .no_session()
            .config(json!({
                "logo": false,
                "icons": "ascii",
                "flavor": "pop-custom",
                "plugins": {
                    "permissions": { "enabled": true },
                    "onboarding": { "plugins": false }
                }
            }))
            .opts;
        opts.mode = Mode::Tui;
        opts.no_user_plugins = false;
        opts.project_trusted = true;
        opts.args = json!({ "no_session": true, "approve_mcps": true });

        let mut vt = OwnedVt::new(env, opts, 120, 16).await;

        let mut yielded_builtins = Vec::new();
        for entry in mare_shared::profile::entries().into_iter().skip(before) {
            if let Some((name, yielded, _reqs)) = parse_builtin_apply_entry(&entry.label)
                && yielded
            {
                yielded_builtins.push(name);
            }
        }
        assert!(
            yielded_builtins.is_empty(),
            "TUI startup with populated custom theme must keep all apply() sync: {yielded_builtins:?}"
        );

        exec(
            &vt.host,
            r#"
            mare.state.set("permissions_intro_shown", true)
            mare.state.set("sandbox_setup_hint_shown", true)
            local orig_notify = mare.ui.notify
            mare.ui.notify = function(msg, lvl)
                if tostring(msg):find("Sandbox file protection is PARTIAL", 1, true) then
                    return
                end
                return orig_notify(msg, lvl)
            end
            "#,
        )
        .await;
        let mut parser = vt100::Parser::new(NonZeroU16::new(16).unwrap(), NonZeroU16::new(120).unwrap(), 2000);
        vt.first_frame().await;
        parser.process(&vt.output());
        let first_text = parser.screen().contents();
        let first_cells = snapshot_vt_cells(parser.screen());

        expose(&vt.host);
        let (frame1_active, frame1_fg): (String, String) = eval(
            &vt.host,
            r#"
            local info = C.cordis:get("theme"):get()
            local accent = mare.ui.style("MareAccent")
            return tostring(info.active or ""), tostring(accent and accent.fg or "")
            "#,
        )
        .await;
        assert_eq!(frame1_active, "pop-custom", "custom active theme must resolve before first TUI paint");
        assert_eq!(frame1_fg.to_lowercase(), "#abcdef");

        pump_until(&mut vt, &mut parser, "startup settled", |vt, _| vt.startup_finished()).await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
            vt.frame().await;
            parser.process(&vt.output());
        }
        let ready_text = parser.screen().contents();
        let ready_cells = snapshot_vt_cells(parser.screen());
        assert_eq!(
            first_cells, ready_cells,
            "first frame with custom active theme must match post-ready frame cell-for-cell\n--- FIRST ---\n{first_text}\n--- READY ---\n{ready_text}"
        );

        let has_unused_after_ready: bool = eval(
            &vt.host,
            r#"
            for _, t in ipairs(C.cordis:get("theme"):list().data) do
                if t.name == "unused-pop" then return true end
            end
            return false
            "#,
        )
        .await;
        assert!(has_unused_after_ready, "theme catalog must enumerate unused themes once ready/listed");
    })
    .await;
}

#[tokio::test]
async fn aliased_theme_filename_resolves_during_lazy_startup_load() {
    crate::suite::tui::local(async {
        let env = TestEnv::new().await;
        let themes_dir = env.config_dir().join("themes");
        std::fs::create_dir_all(&themes_dir).unwrap();
        std::fs::write(
            themes_dir.join("one-halfdark.lua"),
            "return { base = 'dark', palette = { accent = '#123456' } }\n",
        )
        .unwrap();

        let mut opts = env
            .host()
            .faux(json!([]))
            .no_session()
            .config(json!({
                "logo": false,
                "icons": "ascii",
                "flavor": "one-half-dark",
                "plugins": {
                    "permissions": { "enabled": true },
                    "onboarding": { "plugins": false }
                }
            }))
            .opts;
        opts.mode = Mode::Tui;
        opts.no_user_plugins = false;
        opts.project_trusted = true;
        opts.args = json!({ "no_session": true, "approve_mcps": true });

        let mut vt = OwnedVt::new(env, opts, 120, 16).await;
        vt.first_frame().await;
        expose(&vt.host);

        let (active, pref, fg): (String, String, String) = eval(
            &vt.host,
            r#"
            local info = C.cordis:get("theme"):get()
            local accent = mare.ui.style("MareAccent")
            return tostring(info.active or ""), tostring(info.preference or ""), tostring(accent and accent.fg or "")
            "#,
        )
        .await;
        assert_eq!(active, "one-halfdark", "aliased theme filename must load eagerly before full scan");
        assert_eq!(pref, "one-half-dark");
        assert_eq!(fg.to_lowercase(), "#123456");
    })
    .await;
}

#[tokio::test]
async fn auto_flavor_with_lazy_paired_themes_loads_without_startup_error() {
    crate::suite::tui::local(async {
        let env = TestEnv::new().await;
        write_populated_builtin_fixtures(&env);

        let mut opts = env
            .host()
            .faux(json!([]))
            .no_session()
            .config(json!({
                "logo": false,
                "icons": "ascii",
                "flavor": "auto",
                "flavor_dark": "pop-custom",
                "flavor_light": "unused-pop",
                "plugins": {
                    "permissions": { "enabled": true },
                    "onboarding": { "plugins": false }
                }
            }))
            .opts;
        opts.mode = Mode::Tui;
        opts.no_user_plugins = false;
        opts.project_trusted = true;
        opts.args = json!({ "no_session": true, "approve_mcps": true });

        let mut vt = OwnedVt::new(env, opts, 120, 16).await;
        vt.first_frame().await;
        expose(&vt.host);

        let (active, dark, light, fg): (String, String, String, String) = eval(
            &vt.host,
            r#"
            local info = C.cordis:get("theme"):get()
            local accent = mare.ui.style("MareAccent")
            return tostring(info.active or ""), tostring(info.dark or ""), tostring(info.light or ""), tostring(accent and accent.fg or "")
            "#,
        )
        .await;
        assert_eq!(active, "pop-custom", "auto flavor with lazy paired themes must resolve cleanly");
        assert_eq!(dark, "pop-custom");
        assert_eq!(light, "unused-pop");
        assert_eq!(fg.to_lowercase(), "#abcdef");
    })
    .await;
}
