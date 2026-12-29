//! The interface language: when the `locale` option takes effect. No shipped string is pinned.

use mlua::LuaSerdeExt;
use serde_json::{Value, json};

use crate::common::*;

/// A user plugin with dictionaries for two languages, which writes what `app/ready` sees to the
/// `prompt` option, ahead of every other listener.
const GREETER: &str = r#"return {
    name = "greeter",
    apply = function(ctx)
        mare.i18n.register("greeter", "ja", function() return { Hello = "SENTINEL" } end)
        mare.i18n.register("greeter", "zh-CN", function() mare.o.prompt = "loaded"; return {} end)
        ctx:on("app/ready", function()
            mare.o.prompt = mare.i18n.locale() .. " " .. mare.i18n.t("greeter", "Hello")
        end, { prepend = true })
    end,
}"#;

/// The startup screens are drawn before `app/ready`, so the language is active by then, together
/// with a catalog another plugin registered while starting. Both go away with their plugin.
#[tokio::test]
async fn the_locale_option_is_in_effect_before_app_ready_and_catalogs_go_with_their_plugin() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("greeter.lua"), GREETER).unwrap();
        let h = env
            .host()
            .builtins(&["locale-default"])
            .user_plugins()
            .config(json!({ "locale": "ja" }))
            .no_session()
            .build()
            .await;
        assert_eq!(eval::<String>(&h, "return mare.o.prompt").await, "ja SENTINEL");

        unload_plugin(&h.kernel, "greeter").await;
        assert_eq!(eval::<String>(&h, "return mare.i18n.t('greeter', 'Hello')").await, "Hello");
        let after: String = eval(&h, "mare.i18n.use({ 'zh-CN' }) return mare.o.prompt").await;
        assert_eq!(after, "ja SENTINEL", "the waiting loader of an unloaded plugin ran");
        h.shutdown().await;
    })
    .await
}

/// `locale/changed` redraws the whole screen, so it comes once per switch and never for a
/// dictionary or for a value that resolves to the active language.
#[tokio::test]
async fn a_switch_emits_locale_changed_once() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["locale-default"]).no_session().build().await;
        exec(
            &h,
            r#"
            SEEN, OPTION = {}, nil
            mare.on("locale/changed", function(ev)
                SEEN[#SEEN + 1] = ev.locale .. "=" .. table.concat(ev.chain, ",")
            end)
            mare.on("option/changed", function(ev) OPTION = ev.value end)
            mare.i18n.register("probe", "ja", { a = "b" })
            "#,
        )
        .await;
        for tag in ["ja", "ja-JP", "en"] {
            exec(&h, &format!("mare.o.locale = '{tag}'; mare.i18n.register('probe', 'ja', {{}})")).await;
            let applied = format!("return OPTION == '{tag}' and mare.i18n.locale() == '{}'", &tag[..2]);
            wait_until(10, "the option write", || eval::<bool>(&h, &applied)).await;
        }
        let seen = "return table.concat(SEEN, ' ')";
        wait_until(10, "the last switch", || async { eval::<String>(&h, seen).await.ends_with("en=") }).await;
        assert_eq!(eval::<String>(&h, seen).await, "ja=ja en=");
        h.shutdown().await;
    })
    .await
}

/// `match.lua` over the built-in languages and `extra` ones: each case is a `locale` option, the
/// locale variables, and the chain in use.
async fn assert_chains(h: &mare_host::Host, extra: Value, cases: &[(&str, Value, &str)]) {
    global(h, "EXTRA", h.kernel.lua().to_value(&extra).unwrap());
    for (option, vars, expected) in cases {
        global(h, "VARS", h.kernel.lua().to_value(vars).unwrap());
        let chain: String = eval(
            h,
            &format!(
                r#"
                local match = require("locale-default.match")
                local languages = {{ {{ code = "en" }}, {{ code = "zh-CN", fallback = "en" }}, {{ code = "ja", fallback = "en" }} }}
                for _, language in ipairs(EXTRA) do languages[#languages + 1] = language end
                local language = match.resolve("{option}", function(name) return VARS[name] end, languages)
                return table.concat(match.chain(language, languages), " ")
                "#
            ),
        )
        .await;
        assert_eq!(chain, *expected, "locale = {option}, {vars}");
    }
}

/// "auto" takes the first locale variable that is set, even when it says `C`; an installed
/// explicit language wins over them, and one that is not installed counts as "auto" until it is.
/// The empty chain is English.
#[tokio::test]
async fn the_language_comes_from_the_option_then_the_first_locale_variable() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["locale-default"]).no_session().build().await;
        let lang = |value: &str| json!({ "LANG": value });
        assert_chains(
            &h,
            json!([]),
            &[
                ("auto", json!({ "LC_ALL": "ja_JP.UTF-8", "LC_MESSAGES": "en_US", "LANG": "zh_CN.UTF-8" }), "ja"),
                ("auto", json!({ "LC_ALL": "", "LC_MESSAGES": "ja_JP", "LANG": "zh_CN.UTF-8" }), "ja"),
                ("auto", json!({ "LC_ALL": "C", "LANG": "zh_CN.UTF-8" }), ""),
                ("auto", json!({}), ""),
                ("auto", lang("zh_CN.UTF-8"), "zh-CN"),
                ("auto", lang("zh_SG"), "zh-CN"),
                ("auto", lang("zh_TW.UTF-8"), "zh-CN"),
                ("auto", lang("ja_JP.eucJP@x"), "ja"),
                ("auto", lang("en_GB.UTF-8"), ""),
                ("auto", lang("POSIX"), ""),
                ("auto", lang("ko_KR.UTF-8"), ""),
                ("zh-cn", lang("ja_JP.UTF-8"), "zh-CN"),
                ("en", lang("ja_JP.UTF-8"), ""),
                ("ko", lang("ja_JP.UTF-8"), "ja"),
            ],
        )
        .await;
        let extra = json!([
            { "code": "zh-Hant", "fallback": "zh-CN" },
            { "code": "id", "fallback": "en" },
            { "code": "ko", "fallback": "en" },
        ]);
        assert_chains(
            &h,
            extra,
            &[
                ("auto", lang("zh_TW.UTF-8"), "zh-Hant zh-CN"),
                ("zh-Hant-HK", json!({}), "zh-Hant zh-CN"),
                ("zh-Hans-HK", json!({}), "zh-CN"),
                ("auto", lang("in_ID"), "id"),
                ("ko", lang("ja_JP.UTF-8"), "ko"),
            ],
        )
        .await;
        h.shutdown().await;
    })
    .await
}
