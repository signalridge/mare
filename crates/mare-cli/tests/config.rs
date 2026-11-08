//! SPEC §9.1 configuration: layer precedence + sources, lazy.nvim opts merge, did-you-mean
//! warnings, `/reload config` reloading only affected plugins, and disabling / replacing
//! non-core builtins. One test fn: MARE_HOME and MARE_<OPTION> are process-wide.

use std::path::Path;

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

async fn host(cwd: &Path, cli: serde_json::Value) -> std::sync::Arc<Host> {
    Host::new(HostOptions {
        cwd: cwd.to_path_buf(),
        mode: Mode::Print,
        config: cli,
        load_init: true,
        project_trusted: true,
        args: serde_json::json!({ "no_session": true }),
        no_user_plugins: false,
    })
    .await
    .unwrap()
}

async fn eval<T: mlua::FromLuaMulti>(h: &Host, code: &str) -> T {
    h.lua().load(code).set_name("=test").eval_async::<T>().await.unwrap()
}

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
mare.on("model/changed", function() mare._model_changed = true end)
mare.keymap.set("editor", "<C-y>", "transcript")
mare.prompt.remove("probe-sec")
"#;

#[tokio::test]
async fn config_layers_merge_reload_builtins() {
    tokio::task::LocalSet::new().run_until(inner()).await
}

async fn inner() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(work.path()).unwrap();
    unsafe {
        std::env::set_var("MARE_HOME", home.path());
        std::env::set_var("MARE_SCROLL_LINES", "9");
        std::env::set_var("MARE_EDITOR", "nano");
    }
    let cfg_dir = home.path().join("config");
    for name in ["probe", "probe2"] {
        std::fs::create_dir_all(cfg_dir.join("plugins").join(name)).unwrap();
        std::fs::write(cfg_dir.join("plugins").join(name).join("init.lua"), PROBE.replace("NAME", name)).unwrap();
    }
    // replaces the (disabled) builtin `notify`
    std::fs::create_dir_all(cfg_dir.join("plugins/notify")).unwrap();
    std::fs::write(
        cfg_dir.join("plugins/notify/init.lua"),
        r#"return { name = "notify", apply = function() mare._my_notify = true end }"#,
    )
    .unwrap();
    std::fs::write(cfg_dir.join("init.lua"), USER_INIT).unwrap();
    std::fs::create_dir_all(home.path().join("state")).unwrap();
    std::fs::write(home.path().join("state/state.json"), r#"{"model":"faux/other","theme_name":"x"}"#).unwrap();
    std::fs::create_dir_all(cwd.join(".mare")).unwrap();
    std::fs::write(
        cwd.join(".mare/init.lua"),
        r#"mare.setup { notify = "never", scroll_lines = 7 }
           mare.plugin("probe", { a = { y = 3 }, list = { 9 } })"#,
    )
    .unwrap();

    let h = host(&cwd, serde_json::json!({ "editor": "vim" })).await;
    assert!(h.kernel.problems().is_empty(), "{:?}", h.kernel.problems());
    let c = h.kernel.config();

    // --- layer precedence: state < user < project < env < cli, with sources -----------------
    assert_eq!(c["model"], "faux/echo", "user init.lua beats state.json");
    assert_eq!(c["theme_name"], "x", "state.json fills unset keys");
    assert_eq!(c["notify"], "never", "project beats user");
    assert_eq!(c["scroll_lines"], 9, "env beats project");
    assert_eq!(c["editor"], "vim", "cli beats env");
    let (model_src, notify_src, scroll_src, editor_src, state_src): (String, String, String, String, String) = eval(
        &h,
        r#"local s = mare._sources
           return s.model.layer .. " " .. (s.model.where or "?"), s.notify.layer, s.scroll_lines.layer,
                  s.editor.layer, s.theme_name.layer"#,
    )
    .await;
    assert!(model_src.starts_with("user ") && model_src.contains("init.lua:2"), "{model_src}");
    assert_eq!(
        (notify_src.as_str(), scroll_src.as_str(), editor_src.as_str(), state_src.as_str()),
        ("project", "env MARE_SCROLL_LINES", "cli", "state")
    );
    let effort_default: String = eval(&h, "return mare.options.effort.default").await;
    assert_eq!(effort_default, "medium");

    // --- lazy.nvim merge: maps merge recursively, lists replace -------------------------------
    assert_eq!(c["plugins"]["probe"]["a"], serde_json::json!({ "x": 1, "y": 3 }));
    assert_eq!(c["plugins"]["probe"]["list"], serde_json::json!([9]));

    // --- did-you-mean / type warnings (file:line included) ------------------------------------
    let warnings: Vec<String> = eval(&h, "return mare._warnings").await;
    let joined = warnings.join("\n");
    assert!(joined.contains("unknown option `modle` — did you mean `model`?"), "{joined}");
    assert!(joined.contains("option `effort` expects a string, got number"), "{joined}");
    assert!(joined.contains("init.lua:"), "{joined}");

    // --- disabled / replaced non-core builtins; the rest keeps working ------------------------
    let names = h.kernel.def_names();
    assert!(!names.iter().any(|n| n == "usage" || n == "file-ref"), "{names:?}");
    let mine: bool = eval(&h, "return mare._my_notify == true").await;
    assert!(mine, "user plugin replaces the disabled builtin");
    // provider-faux exists only in debug builds or with `--features faux`
    #[cfg(any(debug_assertions, feature = "faux"))]
    {
        let res = h.prompt("hello", serde_json::json!({})).await.unwrap();
        assert!(res.get("error").is_none_or(|e| e.is_null()), "{res}");
    }

    // --- /reload config: only plugins whose opts changed are reloaded ------------------------
    let before: (i64, i64) = eval(&h, "return mare._applies.probe, mare._applies.probe2").await;
    std::fs::write(cfg_dir.join("init.lua"), USER_INIT.replace("n = 1,", "n = 2,")).unwrap();
    let r = h.reload_config().await.unwrap();
    assert_eq!(r["reloaded"], serde_json::json!(["probe2"]), "{r}");
    let after: (i64, i64, i64) = eval(&h, "return mare._applies.probe, mare._applies.probe2, mare._cfg_probe2.n").await;
    // functions in plugin opts survive config layering and reloads
    let cb: i64 = eval(&h, "return mare._cfg_probe2.cb()").await;
    assert_eq!(cb, 42);
    assert_eq!((after.0, after.1, after.2), (before.0, before.1 + 1, 2));
    // a reload without changes reloads nothing
    let r = h.reload_config().await.unwrap();
    assert_eq!(r["reloaded"], serde_json::json!([]), "{r}");
    // mare.prompt.remove hides global and agent-scoped variants, including later registrations
    h.lua().globals().set("CX", h.service_table("context").unwrap()).unwrap();
    h.lua().globals().set("RC", mare_kernel::root_ctx(&h.kernel).unwrap()).unwrap();
    let leaked: bool = eval(
        &h,
        r#"
        CX:section(RC, { name = "probe-sec", text = "GLOBAL-PROBE" })
        CX:section(RC, { name = "probe-sec", agent = "worker", text = "AGENT-PROBE" })
        CX:invalidate(RC)
        local a = CX:system_prompt(RC, nil, nil) or ""
        local b = CX:system_prompt(RC, nil, "worker") or ""
        return (a .. b):find("PROBE") ~= nil
    "#,
    )
    .await;
    assert!(!leaked, "removed section still in the system prompt");
    // init.lua keymaps are replaced, not stacked, by each reload
    let depth: i64 = eval(&h, "return #mare.keymap._maps['ctrl+y']").await;
    assert_eq!(depth, 1);
    h.shutdown().await;

    unsafe {
        std::env::remove_var("MARE_SCROLL_LINES");
        std::env::remove_var("MARE_EDITOR");
    }
}
