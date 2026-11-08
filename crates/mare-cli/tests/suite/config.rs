//! SPEC §9.1 configuration: layer precedence and sources, lazy.nvim opts merge, did-you-mean
//! warnings, disabling / replacing builtins, `/reload config` and init.lua side effects.

use std::sync::Arc;

use crate::common::*;
use mare_host::Host;
use serde_json::json;

const PROBE: &str = r#"return { name = "NAME", config = { a = { x = 0, y = 0 }, list = {}, n = 0 },
  apply = function(ctx, cfg)
    mare._applies = mare._applies or {}
    mare._applies.NAME = (mare._applies.NAME or 0) + 1
    mare._cfg_NAME = cfg
  end }"#;

const USER_INIT: &str = r#"
mare.setup { model = "faux/echo", notify = "always", scroll_lines = 5, modle = "typo" }
mare.o.effort = 42 -- wrong type: warns, still set
mare.plugin("probe", { a = { x = 1, y = 2 }, list = { 1, 2, 3 } })
mare.plugin("probe2", { n = 1, cb = function() return 42 end })
mare.builtins.disable { "usage", "file-ref", "notify" }
mare.keymap.set("editor", "<C-y>", "transcript")
mare.prompt.remove("probe-sec")
"#;

/// state.json < user init.lua < project .mare/init.lua < env MARE_SCROLL_LINES < CLI (`editor`)
async fn setup(env: &mut TestEnv) -> Arc<Host> {
    env.set_var("MARE_SCROLL_LINES", "9");
    env.set_var("MARE_EDITOR", "nano");
    let cfg = env.config_dir();
    for name in ["probe", "probe2"] {
        std::fs::create_dir_all(cfg.join("plugins").join(name)).unwrap();
        std::fs::write(cfg.join("plugins").join(name).join("init.lua"), PROBE.replace("NAME", name)).unwrap();
    }
    // replaces the (disabled) builtin `notify`
    std::fs::create_dir_all(cfg.join("plugins/notify")).unwrap();
    std::fs::write(
        cfg.join("plugins/notify/init.lua"),
        r#"return { name = "notify", apply = function() mare._my_notify = true end }"#,
    )
    .unwrap();
    std::fs::write(cfg.join("init.lua"), USER_INIT).unwrap();
    std::fs::create_dir_all(env.home.path().join("state")).unwrap();
    std::fs::write(env.home.path().join("state/state.json"), r#"{"model":"faux/other","theme_name":"x"}"#).unwrap();
    std::fs::create_dir_all(env.cwd.join(".mare")).unwrap();
    std::fs::write(
        env.cwd.join(".mare/init.lua"),
        r#"mare.setup { notify = "never", scroll_lines = 7 }
           mare.plugin("probe", { a = { y = 3 }, list = { 9 } })"#,
    )
    .unwrap();
    env.host().user_config(true).config(json!({ "editor": "vim" })).no_session().build().await
}

#[tokio::test]
async fn layers_apply_in_precedence_order_and_record_sources() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let c = h.kernel.config();
        assert_eq!(c["model"], "faux/echo", "user init.lua beats state.json");
        assert_eq!(c["theme_name"], "x", "state.json fills unset keys");
        assert_eq!(c["notify"], "never", "project beats user");
        assert_eq!(c["scroll_lines"], 9, "env beats project");
        assert_eq!(c["editor"], "vim", "cli beats env");
        let (model, notify, scroll, editor, state): (String, String, String, String, String) = eval(
            &h,
            r#"local s = mare.config_sources()
               return s.model.layer .. " " .. (s.model.where or "?"), s.notify.layer, s.scroll_lines.layer,
                      s.editor.layer, s.theme_name.layer"#,
        )
        .await;
        assert!(model.starts_with("user ") && model.contains("init.lua:2"), "{model}");
        assert_eq!(
            (notify.as_str(), scroll.as_str(), editor.as_str(), state.as_str()),
            ("project", "env MARE_SCROLL_LINES", "cli", "state")
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn plugin_opts_merge_maps_and_replace_lists() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let c = h.kernel.config();
        assert_eq!(c["plugins"]["probe"]["a"], json!({ "x": 1, "y": 3 }));
        assert_eq!(c["plugins"]["probe"]["list"], json!([9]));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn unknown_and_mistyped_options_warn_with_their_location() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let warnings: Vec<String> = eval(&h, "return mare.config_warnings()").await;
        let joined = warnings.join("\n");
        assert!(joined.contains("unknown option `modle` — did you mean `model`?"), "{joined}");
        assert!(joined.contains("option `effort` expects a string, got number"), "{joined}");
        assert!(joined.contains("init.lua:"), "{joined}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn builtins_can_be_disabled_and_replaced_without_breaking_the_rest() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let names = h.kernel.def_names();
        assert!(!names.iter().any(|n| n == "usage" || n == "file-ref"), "{names:?}");
        assert!(eval::<bool>(&h, "return mare._my_notify == true").await, "user plugin replaces the disabled builtin");
        let res = h.prompt("hello", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reload_config_reloads_only_plugins_whose_opts_changed() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let before: (i64, i64) = eval(&h, "return mare._applies.probe, mare._applies.probe2").await;
        std::fs::write(env.config_dir().join("init.lua"), USER_INIT.replace("n = 1,", "n = 2,")).unwrap();
        let r = h.reload_config().await.unwrap();
        assert_eq!(r["reloaded"], json!(["probe2"]), "{r}");
        let after: (i64, i64, i64) =
            eval(&h, "return mare._applies.probe, mare._applies.probe2, mare._cfg_probe2.n").await;
        assert_eq!(after, (before.0, before.1 + 1, 2));
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe2.cb()").await, 42, "functions in opts survive layering");
        let r = h.reload_config().await.unwrap();
        assert_eq!(r["reloaded"], json!([]), "an unchanged reload reloads nothing: {r}");
        assert_eq!(eval::<i64>(&h, "return #mare.keymap._maps['ctrl+y']").await, 1, "init.lua keymaps don't stack");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn prompt_remove_hides_global_and_agent_scoped_sections() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        global(&h, "CX", h.service_table("context").unwrap());
        global(&h, "RC", mare_kernel::root_ctx(&h.kernel).unwrap());
        let leaked: bool = eval(
            &h,
            r#"CX:section(RC, { name = "probe-sec", text = "GLOBAL-PROBE" })
               CX:section(RC, { name = "probe-sec", agent = "worker", text = "AGENT-PROBE" })
               CX:invalidate(RC)
               local a = CX:system_prompt(RC, nil, nil) or ""
               local b = CX:system_prompt(RC, nil, "worker") or ""
               return (a .. b):find("PROBE") ~= nil"#,
        )
        .await;
        assert!(!leaked, "removed section still in the system prompt");
        h.shutdown().await;
    })
    .await
}
