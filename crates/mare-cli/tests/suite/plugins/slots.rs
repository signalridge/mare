//! Name slots and `plugins.preset` (SPEC §3.5.1 “名字槽位”, §5.8.2 第 3 条 “插件集合的预设”):
//! `plugins.<name>.enabled` switches the whole slot (every source); replacing a definition always
//! takes `override = true`; `plugins.preset = "minimal"` turns off built-ins tagged neither
//! `minimal` nor `provider` as a preset default, which explicit `enabled` values beat.
//!
//! Sources: lazy.nvim `enabled` per spec (`folke/lazy.nvim/lua/lazy/types.lua:57`) and LazyVim's
//! distribution defaults before user files (`LazyVim/lua/lazyvim/config/init.lua:286-300`), per
//! review/decisions/batch-1/fable-v2.md 4.4/4.5. dsh, Codex, Kimi Code and pi have no tests for a
//! preset that switches plugin sets by tag; these cases follow the SPEC's acceptance list.
use crate::common::*;
use serde_json::json;

/// (origin, active) of the effective definition of `name`, or None when no definition is loaded.
fn slot(h: &mare_host::Host, name: &str) -> Option<(String, bool)> {
    h.kernel.plugin_status().into_iter().find(|p| p.0 == name).map(|(_, origin, active)| (origin, active))
}

fn active(h: &mare_host::Host, name: &str) -> bool {
    slot(h, name).is_some_and(|(_, a)| a)
}

fn user_plugin(env: &TestEnv, name: &str, source: &str) {
    let dir = env.config_dir().join("plugins");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{name}.lua")), source).unwrap();
}

async fn config_warnings(h: &mare_host::Host) -> String {
    eval(h, "return table.concat(mare._warnings or {}, '\\n')").await
}

/// `minimal` keeps the built-ins tagged `minimal` and every `provider`; the rest is off.
#[tokio::test]
async fn preset_minimal_keeps_tagged_builtins_and_every_provider() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().config(json!({ "plugins": { "preset": "minimal" } })).build().await;
        for name in [
            "agent",
            "llm",
            "tools",
            "session",
            "context",
            "ui",
            "statusline",
            "commands",
            "theme-default",
            "approvals",
            "approval-review-model",
            "agent-approvals",
            "provider-faux",
            "provider-openai",
        ] {
            assert!(active(&h, name), "{name} is in the minimal set");
        }
        for name in ["review", "jobs", "mcp"] {
            assert!(!active(&h, name), "{name} is turned off by preset minimal");
        }
        assert!(h.prompt("hello", json!({})).await.unwrap()["error"].is_null(), "the minimal set still answers");
        h.shutdown().await;
    })
    .await
}

/// Explicit `enabled` values beat the preset in both directions.
#[tokio::test]
async fn explicit_enabled_beats_preset_minimal() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .no_session()
            .config(json!({ "plugins": {
                "preset": "minimal", "jobs": { "enabled": true }, "statusline": { "enabled": false }
            } }))
            .build()
            .await;
        assert!(active(&h, "jobs"), "explicit true re-enables an untagged built-in");
        assert!(!active(&h, "statusline"), "explicit false turns off a tagged built-in");
        assert!(!active(&h, "review"), "the preset still applies to the rest");
        h.shutdown().await;
    })
    .await
}

/// A slot whose effective definition replaced the built-in (`override = true`) is not a
/// built-in any more: the preset leaves it alone. Turning the slot off removes every source.
#[tokio::test]
async fn preset_skips_an_override_and_enabled_false_closes_the_whole_slot() {
    local(async {
        let env = TestEnv::new().await;
        user_plugin(
            &env,
            "review",
            "return { name = 'review', override = true, apply = function() mare.g.user_review = true end }",
        );
        let h =
            env.host().user_plugins().no_session().config(json!({ "plugins": { "preset": "minimal" } })).build().await;
        assert_eq!(slot(&h, "review"), Some(("user".to_string(), true)), "the replacement is not a built-in");
        assert!(eval::<bool>(&h, "return mare.g.user_review == true").await);
        h.shutdown().await;

        let h = env
            .host()
            .user_plugins()
            .no_session()
            .config(json!({ "plugins": { "review": { "enabled": false } } }))
            .build()
            .await;
        assert!(!active(&h, "review"), "no source of a closed slot loads");
        assert!(!eval::<bool>(&h, "return mare.g.user_review == true").await, "the user definition didn't run");
        assert!(h.plugin_warnings().is_empty(), "a closed slot is a deliberate disable: {:?}", h.plugin_warnings());
        h.shutdown().await;
    })
    .await
}

/// An unknown preset name is a configuration error: reported, then treated as no preset.
#[tokio::test]
async fn an_unknown_preset_is_reported_and_ignored() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.setup { model = 'faux/echo', plugins = { preset = 'tiny' } }\n",
        )
        .unwrap();
        let h = env.host().user_config(false).no_session().build().await;
        let w = config_warnings(&h).await;
        assert!(w.contains("unknown plugins.preset `tiny`") && w.contains("minimal"), "{w}");
        assert!(!w.contains("unknown plugin `preset`"), "preset is a reserved field, not a plugin name: {w}");
        assert!(active(&h, "review"), "an unknown preset turns nothing off");
        h.shutdown().await;
    })
    .await
}

/// `mare.builtins` is gone without an alias: the old key is an unknown option and has no effect.
#[tokio::test]
async fn the_builtins_key_is_gone() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.setup { model = 'faux/echo', builtins = { disabled = { 'review' } } }\nG_BUILTINS = mare.builtins\n",
        )
        .unwrap();
        let h = env.host().user_config(false).no_session().build().await;
        let w = config_warnings(&h).await;
        assert!(w.contains("unknown option `builtins`"), "{w}");
        assert!(active(&h, "review"), "the old key has no effect");
        assert!(eval::<bool>(&h, "return G_BUILTINS == nil").await, "no mare.builtins table");
        h.shutdown().await;
    })
    .await
}

/// `preset` is a reserved field of the `plugins` table: a plugin may not be named so.
#[tokio::test]
async fn a_plugin_named_preset_is_a_naming_error() {
    local(async {
        let env = TestEnv::new().await;
        user_plugin(&env, "preset", "return { name = 'preset', apply = function() mare.g.preset_ran = true end }");
        let opts = env.host().user_plugins().no_session().opts;
        let h = mare_host::Host::new(opts).await.expect("a refused definition must not stop startup");
        assert!(!eval::<bool>(&h, "return mare.g.preset_ran == true").await, "not loaded");
        let warnings = h.plugin_warnings();
        assert!(warnings.iter().any(|w| w.contains("`preset`") && w.contains("reserved")), "{warnings:?}");
        h.shutdown().await;
    })
    .await
}

/// SPEC §3.2: two same-name definitions from one source (here `review.lua` and `review/init.lua`
/// in the user directory) are an error: neither loads, the error names both files, and the
/// built-in of that name stays. It is a warning, not a blocking failure.
#[tokio::test]
async fn two_same_name_definitions_from_one_source_both_stay_out() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(dir.join("review")).unwrap();
        std::fs::write(
            dir.join("review.lua"),
            "return { name = 'review', override = true, apply = function() mare.g.dup_a = true end }",
        )
        .unwrap();
        std::fs::write(
            dir.join("review/init.lua"),
            "return { name = 'review', override = true, apply = function() mare.g.dup_b = true end }",
        )
        .unwrap();
        let opts = env.host().user_plugins().no_session().opts;
        let h = mare_host::Host::new(opts).await.expect("a duplicate must not stop startup");
        assert!(!eval::<bool>(&h, "return mare.g.dup_a or mare.g.dup_b or false").await, "neither definition ran");
        assert_eq!(slot(&h, "review"), Some(("builtin".to_string(), true)), "the built-in stays");
        let warnings = h.plugin_warnings();
        let w = warnings.iter().find(|w| w.contains("`review`")).unwrap_or_else(|| panic!("{warnings:?}"));
        assert!(w.contains("plugins/review.lua") && w.contains("plugins/review)") && w.contains("twice"), "{w}");
        assert!(h.prompt("hello", json!({})).await.unwrap()["error"].is_null(), "not a blocking failure");
        h.shutdown().await;
    })
    .await
}
