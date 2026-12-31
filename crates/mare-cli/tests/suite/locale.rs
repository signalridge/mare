//! The interface language: when the `locale` option takes effect, the `locale` service and
//! /language, and that the language never reaches the model. Translations themselves are data
//! (`scripts/check_i18n.py`); no shipped string is pinned.

use mare_tui::tty::{KeyCode, Modifiers};
use mlua::LuaSerdeExt;
use serde_json::{Value, json};

use crate::common::*;
use crate::suite::tui::Term;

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

async fn assert_os_language_cases(
    h: &mare_host::Host,
    extra: Value,
    cases: &[(&str, Value, Value, &str, &str, usize)],
) {
    global(h, "EXTRA", h.kernel.lua().to_value(&extra).unwrap());
    for (option, vars, os_langs, expected_chain, expected_source, expected_calls) in cases {
        global(h, "VARS", h.kernel.lua().to_value(vars).unwrap());
        global(h, "OS_LANGS", h.kernel.lua().to_value(os_langs).unwrap());
        let got: String = eval(
            h,
            &format!(
                r#"
                local match = require("locale-default.match")
                local languages = {{ {{ code = "en" }}, {{ code = "zh-CN", fallback = "en" }}, {{ code = "ja", fallback = "en" }} }}
                for _, language in ipairs(EXTRA) do languages[#languages + 1] = language end
                local calls = 0
                local language, source = match.resolve(
                    "{option}",
                    function(name) return VARS[name] end,
                    languages,
                    function() calls = calls + 1; return OS_LANGS end
                )
                return table.concat(match.chain(language, languages), " ") .. "|" .. source .. "|" .. calls
                "#
            ),
        )
        .await;
        assert_eq!(
            got,
            format!("{expected_chain}|{expected_source}|{expected_calls}"),
            "locale={option}, vars={vars}, os_langs={os_langs}"
        );
    }
}

/// The OS UI language list is read only when no installed `locale` option and none of `LC_ALL`,
/// `LC_MESSAGES`, `LANG` decides; entries are tried in order through the same matching rules.
/// On platforms other than Windows and macOS, `mare.env.languages()` returns an empty table.
#[tokio::test]
async fn the_os_languages_decide_only_when_the_option_and_locale_variables_are_empty() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["locale-default"]).no_session().build().await;
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let raw: String = eval(&h, "local t = mare.env.languages(); return type(t) .. ':' .. #t").await;
            assert_eq!(raw, "table:0");
        }
        let empty = json!({});
        let all_empty = json!({ "LC_ALL": "", "LC_MESSAGES": "", "LANG": "" });
        assert_os_language_cases(
            &h,
            json!([]),
            &[
                // Explicit installed options never read the OS list.
                ("ja", empty.clone(), json!(["zh-CN"]), "ja", "option", 0),
                ("en", empty.clone(), json!(["ja-JP"]), "", "option", 0),
                // Non-empty environment variables always win (even C / POSIX / en_US.UTF-8).
                ("auto", json!({ "LC_ALL": "C", "LANG": "zh_CN.UTF-8" }), json!(["ja-JP"]), "", "default", 0),
                ("auto", json!({ "LC_ALL": "POSIX" }), json!(["ja-JP"]), "", "default", 0),
                (
                    "auto",
                    json!({ "LC_ALL": "", "LC_MESSAGES": "", "LANG": "en_US.UTF-8" }),
                    json!(["ja-JP"]),
                    "",
                    "system",
                    0,
                ),
                // All three unset or all three empty strings read the OS list once.
                ("auto", empty.clone(), json!(["ja-JP", "en-US"]), "ja", "system", 1),
                ("auto", all_empty.clone(), json!(["ja-JP", "en-US"]), "ja", "system", 1),
                ("auto", empty.clone(), json!([]), "", "default", 1),
                // Ordered list: unsupported first falls through to the second entry; en-US stops.
                ("auto", empty.clone(), json!(["pt-BR", "ja-JP", "en-US"]), "ja", "system", 1),
                ("auto", empty.clone(), json!(["en-US", "ja-JP"]), "", "system", 1),
                // Uninstalled explicit tag falls back to auto and consults the OS list.
                ("ko", empty.clone(), json!(["ja-JP"]), "ja", "system", 1),
                // Real OS tag forms with built-in languages only (design 1.3.4 step 3:
                // zh-Hant-TW falls back to zh-CN when zh-Hant is not installed).
                ("auto", empty.clone(), json!(["zh-Hans-CN"]), "zh-CN", "system", 1),
                ("auto", empty.clone(), json!(["zh-Hant-TW"]), "zh-CN", "system", 1),
                ("auto", empty.clone(), json!(["ja"]), "ja", "system", 1),
                ("auto", empty.clone(), json!(["en-US"]), "", "system", 1),
                ("auto", empty.clone(), json!(["pt-BR"]), "", "default", 1),
                ("auto", empty.clone(), json!(["ja-JP-u-ca-japanese"]), "ja", "system", 1),
                ("auto", empty.clone(), json!(["zh-Hans-CN-u-co-pinyin"]), "zh-CN", "system", 1),
            ],
        )
        .await;
        let extra = json!([
            { "code": "zh-Hant", "fallback": "zh-CN" },
            { "code": "pt-BR", "fallback": "en" },
        ]);
        assert_os_language_cases(
            &h,
            extra,
            &[
                ("auto", empty.clone(), json!(["zh-Hans-CN"]), "zh-CN", "system", 1),
                ("auto", empty.clone(), json!(["zh-Hant-TW"]), "zh-Hant zh-CN", "system", 1),
                ("auto", empty.clone(), json!(["zh-Hant-TW-u-ca-roc"]), "zh-Hant zh-CN", "system", 1),
                ("auto", empty.clone(), json!(["pt-BR", "ja-JP"]), "pt-BR", "system", 1),
            ],
        )
        .await;
        h.shutdown().await;
    })
    .await
}

/// A language pack: Korean, over Japanese for what it lacks.
const KOREAN_PACK: &str = r#"return {
    name = "lang-ko",
    inject = { "locale" },
    apply = function(ctx)
        mare.i18n.register("greeter", "ko", { Hello = "SENTINEL-KO" })
        ctx.locale:add_language({ code = "ko", label = "한국어", fallback = "ja" })
    end,
}"#;

/// A `locale` option naming a language that no plugin has added yet waits for it, and the language
/// leaves with its plugin (dsh packages/client/locale/tests/locale.client.spec.ts:298).
#[tokio::test]
async fn a_language_pack_is_adopted_when_it_loads_and_leaves_with_its_plugin() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("lang-ko.lua"), KOREAN_PACK).unwrap();
        let h = env
            .host()
            .builtins(&["locale-default"])
            .user_plugins()
            .config(json!({ "locale": "ko" }))
            .no_session()
            .build_exposed()
            .await;
        exec(&h, "mare.i18n.register('greeter', 'ja', { Bye = 'SENTINEL-JA' })").await;
        let texts = "return mare.i18n.t('greeter', 'Hello') .. ' ' .. mare.i18n.t('greeter', 'Bye')";
        assert_eq!(eval::<String>(&h, texts).await, "SENTINEL-KO SENTINEL-JA");

        unload_plugin(&h.kernel, "lang-ko").await;
        assert_eq!(eval::<String>(&h, texts).await, "Hello Bye");
        let left: String = eval(
            &h,
            r#"local codes = {}
               for _, language in ipairs(C.cordis:get("locale"):list().data) do codes[#codes + 1] = language.code end
               return mare.o.locale .. ": " .. table.concat(codes, " ")"#,
        )
        .await;
        assert_eq!(left, "ko: en zh-CN ja");
        h.shutdown().await;
    })
    .await
}

/// The chain of fallbacks always ends, and a language has one owner (dsh
/// packages/client/locale/tests/locale.client.spec.ts:240, :283).
#[tokio::test]
async fn a_conflicting_language_is_refused_and_changes_nothing() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["locale-default"]).no_session().build_exposed().await;
        exec(
            &h,
            r#"
            LOCALE = C.cordis:get("locale")
            function add(code, fallback)
                return LOCALE:add_language({ code = code, label = code, fallback = fallback })
            end
            function refused(code, fallback, why)
                local before = mare.json.encode(LOCALE:list())
                local ok, err = pcall(add, code, fallback)
                assert(not ok, code .. " was added")
                assert(tostring(type(err) == "table" and err.message or err):find(why, 1, true), tostring(err))
                assert(mare.json.encode(LOCALE:list()) == before, "the languages changed")
            end
            refused("EN", "en", "already installed")
            refused("ja", "en", "already installed")
            refused("ko", "xx", "not installed")
            refused("ko", "ko", "cycle")
            -- a cycle through a language whose fallback was unloaded and comes back
            local remove = add("fr", "en")
            add("fr-CA", "fr")
            remove()
            refused("de", "fr-CA", "not installed")
            refused("fr", "fr-CA", "cycle")
            "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}

fn rpc_with_system_language(env: &TestEnv, lang: &str, args: &[&str]) -> rpc::RpcClient {
    let vars = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), env.home.path().display().to_string()),
        ("LANG".to_string(), lang.to_string()),
    ]);
    let args = [&["--rpc", "--model", "faux/echo", "--no-session"], args].concat();
    let mut client =
        rpc::RpcClient::spawn_with_env_removed(&args, &vars, &env.cwd, &["MARE_LOCALE", "LC_ALL", "LC_MESSAGES"]);
    client.call("initialize", json!({ "protocol_version": "3.0", "client": { "name": "locale" } }));
    client
}

/// A client follows and sets the language; a saved choice wins over the system on the next start
/// and loses to init.lua.
#[tokio::test]
async fn a_client_selects_the_language_and_a_saved_one_survives_a_restart() {
    let env = TestEnv::new().await;
    let start = |args: &[&str]| rpc_with_system_language(&env, "zh_CN.UTF-8", args);
    let snapshot = |locale: &str, preference: &str, source: &str| json!({ "locale": locale, "preference": preference, "source": source });
    let system = snapshot("zh-CN", "auto", "system");

    let mut client = start(&[]);
    client.call("events.subscribe", json!({ "scope": "all" }));
    assert_eq!(client.call("locale.get", json!({})), system);
    let languages = client.call("locale.list", json!({}));
    assert_eq!(languages["data"][0], json!({ "code": "en", "label": "English", "origin": "builtin" }));
    client.events.clear();
    let selected = client.call("locale.select", json!({ "locale": "ja", "save": true }));
    assert_eq!(selected, snapshot("ja", "ja", "option"));
    let event = client.wait_event("locale/changed");
    assert_eq!((&event["data"]["locale"], &event["data"]["chain"]), (&json!("ja"), &json!(["ja"])), "{event}");
    let unknown = client.call_err("locale.select", json!({ "locale": "xx" }));
    assert_eq!(unknown["data"], json!({ "code": "locale.unknown_locale" }), "{unknown}");
    // without a UI the command answers with text instead of a picker
    let listed = client.call("commands.run", json!({ "line": "/language" }));
    assert!(listed["result"].as_str().unwrap().contains("auto, en, zh-CN, ja"), "{listed}");
    client.shutdown_and_wait();

    let mut client = start(&[]);
    assert_eq!(client.call("locale.get", json!({})), snapshot("ja", "ja", "option"));
    client.shutdown_and_wait();
    let mut client = start(&["--clean"]);
    assert_eq!(client.call("locale.get", json!({})), system);
    client.shutdown_and_wait();

    std::fs::create_dir_all(env.config_dir()).unwrap();
    let init = env.config_dir().join("init.lua");
    std::fs::write(&init, "mare.o.locale = 'en'").unwrap();
    let mut client = start(&[]);
    assert_eq!(client.call("locale.get", json!({})), snapshot("en", "en", "option"));
    client.call("commands.run", json!({ "line": "/language auto" }));
    assert_eq!(client.call("locale.get", json!({})), system);
    client.shutdown_and_wait();
    std::fs::remove_file(&init).unwrap();
    let mut client = start(&[]);
    assert_eq!(client.call("locale.get", json!({})), system, "`auto` removes the saved language");
    client.shutdown_and_wait();
}

/// Moving through the /language list shows each language at once; Esc brings back the language and
/// leaves the option and `state.json` alone, Enter saves (dim crates/dim-cli/src/ui/language_panel.rs:49-58).
#[tokio::test]
async fn the_language_picker_previews_restores_and_saves() {
    crate::suite::tui::local(async {
        let config = json!({ "plugins": { "locale-default": { "enabled": true } } });
        let mut t = Term::with(json!([]), config, 100, 30).await;
        let now = "return mare.i18n.locale() .. ' ' .. tostring((mare.config_sources().locale or {}).layer) .. ' '
            .. tostring(mare.state.read().locale)";
        let start: String = eval(&t.vt.host, now).await;
        assert!(start.starts_with("en ") && start.ends_with(" nil"), "{start}");

        t.vt.type_str("/language");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the picker", |s| s.contains("日本語")).await;
        let shows = async |t: &mut Term, code: &str| {
            for _ in 0..200 {
                t.step().await;
                if eval::<String>(&t.vt.host, "return mare.i18n.locale()").await == code {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            panic!("{code} was never shown:\n{}", t.screen());
        };
        t.key(KeyCode::Down, Modifiers::NONE);
        shows(&mut t, "zh-CN").await;
        t.key(KeyCode::Down, Modifiers::NONE);
        shows(&mut t, "ja").await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        shows(&mut t, "en").await;
        assert_eq!(eval::<String>(&t.vt.host, now).await, start);

        t.until("the picker closed", |s| !s.contains("日本語")).await;
        t.vt.type_str("/language");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the picker again", |s| s.contains("日本語")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the saved language", |s| s.contains("日本語") && !s.contains("简体中文")).await;
        assert_eq!(eval::<String>(&t.vt.host, now).await, "ja runtime ja");
    })
    .await
}

fn sse(item: Value) -> Resp {
    let done =
        json!({ "type": "response.completed", "response": { "usage": { "input_tokens": 5, "output_tokens": 1 } } });
    Resp::sse(format!("data: {}\n\ndata: {done}\n\n", json!({ "type": "response.output_item.done", "item": item })))
}

/// The request bodies of a turn whose tool call is denied in the approval prompt, and that prompt.
async fn denied_turn(locale: &str) -> (Vec<String>, String) {
    let server = MockServer::start().await;
    server.route(
        "/openai/responses",
        vec![
            sse(json!({ "type": "function_call", "call_id": "call_1", "name": "write",
                "arguments": "{\"path\":\"a.txt\",\"content\":\"A\"}" })),
            sse(json!({ "type": "message", "role": "assistant",
                "content": [{ "type": "output_text", "text": "ANSWERED" }] })),
        ],
    );
    let mut env = TestEnv::new().await;
    env.set_var("OPENAI_API_KEY", "test-openai");
    let (home, cwd) = (env.home.path().display().to_string(), env.cwd.display().to_string());
    let config = json!({
        "locale": locale,
        "model": "openai/gpt-6.1-terra",
        "plugins": {
            "locale-default": { "enabled": true },
            "provider-openai": { "base_url": format!("{}/openai", server.base), "transport": "http" },
            "permissions": { "enabled": true, "preset": "read-only" },
        }
    });
    let mut term = Term::in_env(env, json!([]), config, json!({ "no_session": true }), 100, 30).await;
    term.submit("write a").await;
    term.until("the approval prompt", |s| s.contains("(n)")).await;
    let prompt = term.screen();
    term.key(KeyCode::Char('n'), Modifiers::NONE);
    term.until("the reason input", |s| !s.contains("(n)")).await;
    term.key(KeyCode::Enter, Modifiers::NONE);
    term.idle().await;
    let json_escaped = |s: &str| {
        let q = serde_json::to_string(s).unwrap();
        q[1..q.len() - 1].to_owned()
    };
    let (home_json, cwd_json) = (json_escaped(&home), json_escaped(&cwd));
    let bodies = server
        .requests()
        .iter()
        .filter(|request| request.path == "/openai/responses")
        .map(|request| {
            let mut body = request.json();
            body.as_object_mut().unwrap().remove("prompt_cache_key"); // the session id
            body.to_string()
                .replace(&home_json, "<home>")
                .replace(&cwd_json, "<cwd>")
                .replace(&home, "<home>")
                .replace(&cwd, "<cwd>")
        })
        .collect();
    (bodies, prompt)
}

/// Model-facing text stays English: system prompt, tools and a denied call's result are the same
/// under another interface language.
#[tokio::test]
async fn the_locale_does_not_change_model_requests() {
    crate::suite::tui::local(async {
        let (english, prompt) = denied_turn("en").await;
        let (chinese, translated) = denied_turn("zh-CN").await;
        assert!(
            prompt.contains("Deny") && !translated.contains("Deny"),
            "the prompt follows the locale:\n{translated}"
        );
        assert_eq!(english.len(), 2, "{english:?}");
        assert_eq!(english, chinese);
    })
    .await
}

const CARD_FIXTURE: &str = r#"return {
    name = "card-fixture",
    inject = { "ui", "session", "commands" },
    apply = function(ctx)
        mare.i18n.register("card-fixture", "zh-CN", {
            ["Fixture title"] = "SENTINEL_CARD_TITLE",
            ["Plan body"] = "SENTINEL_MARKDOWN",
        })
        ctx.commands:register("emit-card", {
            run = function()
                assert(ctx.ui:card({ title = "Fixture title", markdown = "Plan body", persist = true }))
                local owner = ctx.session:identity()
                ctx.session:add_record("ui/card", {
                    title = "Legacy title",
                    markdown = "Legacy body",
                    kind = "info",
                    after_entry_id = ctx.session:leaf(),
                }, { persist = true, sync = true, owner = owner })
            end,
        })
    end,
}"#;

async fn card_term(env: TestEnv, script: Value, locale: &str, args: Value) -> Term {
    let mut b = env
        .host()
        .builtins(&["locale-default", "commands"])
        .user_plugins()
        .faux(script)
        .config(json!({
            "locale": locale,
            "logo": false,
            "terminal": { "alternate_screen": "never" },
            "plugins": { "locale-default": { "enabled": true }, "onboarding": { "plugins": false } },
        }))
        .args(args);
    b.opts.mode = mare_shared::ui::Mode::Tui;
    b.opts.load_init = false;
    let owned = crate::suite::tui::OwnedVt::new(env, b.opts, 100, 30).await;
    let mut t = Term::from_vt(
        owned,
        vt100::Parser::new(std::num::NonZeroU16::new(30).unwrap(), std::num::NonZeroU16::new(100).unwrap(), 2000),
    );
    t.step().await;
    t
}

/// Persisted `ui/card` records store the English source title and caller `ns`; draw and replay
/// translate the title in the reader's language, legacy records without `ns` keep their title,
/// and markdown content is never translated.
#[tokio::test]
async fn a_persisted_card_stores_english_and_replays_in_the_readers_language() {
    crate::suite::tui::local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("card-fixture.lua"), CARD_FIXTURE).unwrap();

        let mut term = card_term(env, json!([{ "text": "seed" }]), "zh-CN", json!({})).await;
        term.submit("hi").await;
        term.idle().await;
        term.vt.type_str("/emit-card");
        term.key(KeyCode::Enter, Modifiers::NONE);
        term.until("fixture card drawn", |s| s.contains("SENTINEL_CARD_TITLE")).await;
        let live = term.history();
        assert!(live.contains("SENTINEL_CARD_TITLE"), "live card title should be translated:\n{live}");
        assert!(!live.contains("Fixture title"), "live card title must not stay English:\n{live}");
        assert!(
            live.contains("Plan body") && !live.contains("SENTINEL_MARKDOWN"),
            "markdown must stay verbatim:\n{live}"
        );

        global(&term.vt.host, "S", term.vt.host.service_table("session").unwrap());
        let (session_id, session_path, stored_json): (String, String, String) = eval(
            &term.vt.host,
            r#"
            local info = S:info()
            local cards = S:list_records("ui/card", { loaded_only = true }).data
            return info.session_id, info.path, mare.json.encode(cards[1])
            "#,
        )
        .await;
        let stored: Value = serde_json::from_str(&stored_json).unwrap();
        assert_eq!(stored["ns"], json!("card-fixture"), "card record must store caller ns: {stored}");
        assert_eq!(stored["title"], json!("Fixture title"), "card record must store English title: {stored}");
        assert_eq!(stored["markdown"], json!("Plan body"), "card record must store verbatim markdown: {stored}");
        let saved_text = std::fs::read_to_string(&session_path).expect("persisted session file");
        let saved_name = std::path::Path::new(&session_path).file_name().unwrap().to_owned();
        drop(term);

        for (locale, want_title, forbid_title) in
            [("en", "Fixture title", "SENTINEL_CARD_TITLE"), ("zh-CN", "SENTINEL_CARD_TITLE", "Fixture title")]
        {
            let env2 = TestEnv::new().await;
            let plugins2 = env2.config_dir().join("plugins");
            std::fs::create_dir_all(&plugins2).unwrap();
            std::fs::write(plugins2.join("card-fixture.lua"), CARD_FIXTURE).unwrap();
            let dst_dir = env2.home.path().join("state/sessions").join(mare_store::cwd_slug(&env2.cwd));
            std::fs::create_dir_all(&dst_dir).unwrap();
            let (first, rest) = saved_text.split_once('\n').expect("session header line");
            let mut header: Value = serde_json::from_str(first).unwrap();
            header["cwd"] = json!(env2.cwd.display().to_string());
            std::fs::write(dst_dir.join(&saved_name), format!("{header}\n{rest}")).unwrap();
            let mut resumed = card_term(env2, json!([]), locale, json!({ "resume": session_id })).await;
            resumed.until("replayed cards", |s| s.contains(want_title) && s.contains("Legacy title")).await;
            let hist = resumed.history();
            assert!(
                hist.contains(want_title) && !hist.contains(forbid_title),
                "locale={locale} id={session_id}:\n{hist}"
            );
            assert!(hist.contains("Plan body") && !hist.contains("SENTINEL_MARKDOWN"), "locale={locale}:\n{hist}");
            assert!(hist.contains("Legacy title") && hist.contains("Legacy body"), "locale={locale}:\n{hist}");
        }
    })
    .await
}

/// Switching `locale` updates the idle placeholder (which `ui.Editor:apply()` leaves unset when
/// unmodified), the idle undo hint (pushed to status bar), and the working line without restarting.
#[tokio::test]
async fn switching_locale_redraws_placeholder_and_undo_hint() {
    crate::suite::tui::local(async {
        let config = json!({
            "locale": "en",
            "terminal": { "alternate_screen": "always" },
            "plugins": {
                "locale-default": { "enabled": true },
                "ui": { "double_esc_ms": 5000 },
            },
        });
        let mut t = Term::with(json!([{ "text": "done" }]), config, 100, 30).await;
        t.until("en placeholder", |s| s.contains("Ask mare anything")).await;

        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("en undo hint", |s| s.contains("again to undo")).await;

        exec(&t.vt.host, "mare.o.locale = 'zh-CN'").await;
        t.until("zh-CN placeholder and undo hint", |s| {
            !s.contains("Ask mare anything") && !s.contains("again to undo") && s.contains("撤销")
        })
        .await;

        exec(&t.vt.host, "mare.o.locale = 'en'").await;
        t.until("en placeholder and undo hint restored", |s| {
            s.contains("Ask mare anything") && s.contains("again to undo")
        })
        .await;
    })
    .await
}

/// The task dock translates host-assigned waiting reasons in the reader's locale while keeping
/// the `tasks` service contract field English and leaving plugin-supplied manual reasons verbatim.
#[tokio::test]
async fn dock_waiting_reason_follows_locale_in_zh_cn() {
    crate::suite::tui::local(async {
        let config = json!({
            "locale": "zh-CN",
            "terminal": { "alternate_screen": "always" },
            "plugins": {
                "locale-default": { "enabled": true },
                "tasks": { "enabled": true },
            },
        });
        let mut t = Term::with(json!([]), config, 100, 30).await;
        expose(&t.vt.host);
        let service_reason: String = eval(
            &t.vt.host,
            r#"
            local ts = C.cordis:get("tasks")
            local info = C.cordis:get("session"):info()
            ts:register({ task_id = "sub-a", kind = "subagent", label = "Alpha", subagent_id = "sa-a" })
            ts:register({ task_id = "sub-b", kind = "subagent", label = "Beta", subagent_id = "sa-b" })
            ts:register({ task_id = "sub-c", kind = "subagent", label = "Gamma" })
            ts:update({ task_id = "sub-c", waiting = true, waiting_reason = "Custom plugin wait" })
            local oa = { subagent_id = "sa-a", parent_session_id = info.session_id, parent_session_epoch = info.session_epoch }
            local ob = { subagent_id = "sa-b", parent_session_id = info.session_id, parent_session_epoch = info.session_epoch }
            C.cordis:emit("agent/child-approval", { request_id = "req-1", origin = oa })
            C.cordis:emit("agent/approval-queue", { pending = { ob } })
            return tostring(ts:get("sub-a").waiting_reason)
            "#,
        )
        .await;
        assert_eq!(service_reason, "Waiting for approval", "service contract stays English");
        t.until("translated waiting reasons in dock", |s| {
            s.contains("Alpha")
                && s.contains("Beta")
                && s.contains("Gamma")
                && s.contains("等待审批")
                && s.contains("等待审批（#1）")
                && s.contains("Custom plugin wait")
        })
        .await;
        let screen = t.screen();
        assert!(!screen.contains("Waiting for approval"), "dock leaked English waiting reason:\n{screen}");
    })
    .await
}

/// The subagent approval dialog's remember-rule line is rendered from the host snapshot's
/// verified rule in the active locale rather than English, even when Lua's text is overridden.
#[tokio::test]
async fn subagent_remember_rule_line_follows_locale_in_zh_cn() {
    crate::suite::tui::local(async {
        let config = json!({
            "locale": "zh-CN",
            "terminal": { "alternate_screen": "always" },
            "plugins": {
                "locale-default": { "enabled": true },
            },
        });
        let mut t = Term::with(json!([]), config, 100, 30).await;
        let desc_en = mare_binding::approval::describe_rule(&json!({
            "tool": "write",
            "decision": "allow",
            "expires": "session",
        }));
        assert_eq!(desc_en, "don't ask again for `write` calls, for this sub-agent's session");
        exec(
            &t.vt.host,
            r#"
            local binding = { owner = "o1", turn = "t1", request = "r1", snapshot = "s1" }
            local lease = mare.approvals.register_snapshot(binding, {
                call = { name = "write", arguments = { path = "a.txt", content = "x" }, origin = { label = "First helper" } },
                verdict = {
                    amendment = {
                        tool = "write",
                        decision = "allow",
                        expires = "session",
                        description = "SPOOFED",
                    },
                },
            })
            mare.task.spawn(function()
                mare.ui.approve({
                    approval_binding = binding,
                    approval_arguments = { path = "a.txt", content = "x" },
                    tool = "write",
                    choices = { "allow", "allow_amend", "deny" },
                    origin = { label = "First helper" },
                    amendment_description = "IGNORED",
                })
                lease:release()
            end)
            "#,
        )
        .await;
        t.until("translated remember rule line", |s| s.contains("允许并记住 (A):")).await;
        let screen = t.screen();
        assert!(
            screen.contains("不再询问") && !screen.contains("don't ask again") && !screen.contains("SPOOFED"),
            "subagent remember-rule line must be localized from the verified rule:\n{screen}"
        );
        assert!(
            screen.contains("对 `write` 调用 不再询问"),
            "zh-CN approval rule must keep spaces around the backticked code word:\n{screen}"
        );
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("dialog closed", |s| !s.contains("允许并记住 (A):")).await;
    })
    .await
}

/// Non-interactive `/status` (Q5) and `/report`'s written Markdown file stay English even when
/// `locale = "zh-CN"`.
#[tokio::test]
async fn headless_status_and_report_stay_english_under_zh_cn() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["locale-default", "commands", "session", "llm", "usage", "permissions"])
            .config(json!({ "locale": "zh-CN" }))
            .build()
            .await;
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());
        let status: String = eval(&h, r#"return CM:run("/status").result"#).await;
        assert!(
            status.contains("version") && status.contains("model") && status.contains("Usage"),
            "headless /status must stay English:\n{status}"
        );
        assert!(
            !status.contains("版本") && !status.contains("用量") && !status.contains("登录状态"),
            "headless /status must not translate labels under zh-CN:\n{status}"
        );

        let doctor: String = eval(&h, r#"return CM:run("/doctor").result"#).await;
        assert!(
            doctor.contains("version")
                && doctor.contains("model")
                && doctor.contains("plugins")
                && doctor.contains("credential sources")
                && doctor.contains("1 loaded, 0 skipped, 0 warning(s)"),
            "headless /doctor must stay English:\n{doctor}"
        );
        assert!(
            !doctor.contains("诊断")
                && !doctor.contains("凭据来源")
                && !doctor.contains("包锁")
                && !doctor.contains("插件名称"),
            "headless /doctor must not translate checks under zh-CN:\n{doctor}"
        );

        let receipt: String = eval(&h, r#"return CM:run("/report").result"#).await;
        assert!(receipt.contains("Report saved to "), "unexpected receipt: {receipt}");
        let reports_dir = env.home.path().join("state").join("reports");
        let report_file = std::fs::read_dir(&reports_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().and_then(|s| s.to_str()) == Some("md"))
            .expect("report file written");
        let body = std::fs::read_to_string(&report_file).unwrap();
        assert!(
            body.contains("# mare report")
                && body.contains("## Checks")
                && body.contains("## Plugins")
                && body.contains("## Options set"),
            "report file must stay English:\n{body}"
        );
        assert!(
            !body.contains("全部检查通过") && !body.contains("诊断"),
            "report file must not contain translated UI text:\n{body}"
        );
        h.shutdown().await;
    })
    .await
}

/// Selecting the translated "View read-only" option in the resume-cwd picker must dispatch by
/// action id rather than comparing `items[i].label` against English text.
#[tokio::test]
async fn resume_cwd_picker_selects_readonly_under_zh_cn() {
    crate::suite::tui::local(async {
        let config = json!({
            "locale": "zh-CN",
            "terminal": { "alternate_screen": "always" },
            "plugins": {
                "locale-default": { "enabled": true },
                "session": { "enabled": true, "resume_cwd": "ask" },
            },
        });
        let mut t = Term::build(json!([]), config, json!({}), 100, 30, |env| {
            let other_dir = env.home.path().join("other-project");
            std::fs::create_dir_all(&other_dir).unwrap();
            let store_dir = env.home.path().join("state").join("sessions").join(mare_store::cwd_slug(&env.cwd));
            std::fs::create_dir_all(&store_dir).unwrap();
            let sid = "01950000-0000-7000-8000-000000000099";
            let path = store_dir.join(format!("{sid}.jsonl"));
            let header = json!({
                "type": "session",
                "version": mare_store::CURRENT_VERSION,
                "session_id": sid,
                "cwd": other_dir.to_string_lossy(),
                "created_at_ms": 1_700_000_000_000u64,
            });
            let msg = json!({
                "type": "message",
                "entry_id": "e1",
                "message": { "role": "user", "content": [{ "type": "text", "text": "hello from other" }] },
            });
            std::fs::write(&path, format!("{header}\n{msg}\n")).unwrap();
        })
        .await;
        let path = t
            ._env
            .home
            .path()
            .join("state")
            .join("sessions")
            .join(mare_store::cwd_slug(&t._env.cwd))
            .join("01950000-0000-7000-8000-000000000099.jsonl");
        global(&t.vt.host, "SESS", t.vt.host.service_table("session").unwrap());
        t.submit(&format!("/resume {}", path.to_string_lossy())).await;
        t.until("resume cwd picker", |s| s.contains("只读查看")).await;
        // Move down to the last row ("View read-only" / "只读查看") and confirm.
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("opened read-only", |s| s.contains("只读视图") || s.contains("hello from other")).await;
        let readonly: bool = eval(&t.vt.host, r#"return SESS:info().readonly == true"#).await;
        assert!(readonly, "choosing translated View read-only must open the session read-only");
    })
    .await
}

/// `/model` keeps its picker chrome translated while filtering and selection still match the
/// untranslated model ref/id.
#[tokio::test]
async fn model_picker_filters_by_id_under_zh_cn() {
    crate::suite::tui::local(async {
        let config = json!({
            "locale": "zh-CN",
            "terminal": { "alternate_screen": "always" },
            "plugins": {
                "locale-default": { "enabled": true },
            },
        });
        let mut t = Term::with(json!([]), config, 100, 30).await;
        global(&t.vt.host, "LLM", t.vt.host.service_table("llm").unwrap());
        exec(
            &t.vt.host,
            r#"
            LLM:register_provider({
                provider = "picktest",
                label = "Picktest",
                no_key = true,
                models = {
                    { model_id = "alpha-one", name = "Alpha One" },
                    { model_id = "beta-two", name = "Beta Two" },
                },
                stream = function() end,
            })
            "#,
        )
        .await;
        t.submit("/model").await;
        t.until("model picker in zh-CN", |s| s.contains("选择模型")).await;
        for ch in "beta-two".chars() {
            t.key(KeyCode::Char(ch), Modifiers::NONE);
        }
        t.until("filtered to beta-two", |s| s.contains("picktest/beta-two") && !s.contains("alpha-one")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("model picker closed", |s| !s.contains("选择模型")).await;
        wait_until(5, "model switched", || async {
            eval::<String>(&t.vt.host, r#"return LLM:current() and LLM:current().ref or """#).await
                == "picktest/beta-two"
        })
        .await;
    })
    .await
}

/// Round-2 built-in command i18n checks under `zh-CN`: `/status` login hints and bare
/// `configured`, `/doctor` plugin check names and fixed sentences (TUI translated, headless
/// English), `/clone` refusal, `/model nope/x` toast wrapper, `/theme` and `/language` `builtin`
/// origin label, and `usage` 1h cache-write wording.
#[tokio::test]
async fn built_in_command_details_translate_in_tui_under_zh_cn() {
    crate::suite::tui::local(async {
        let config = json!({
            "locale": "zh-CN",
            "terminal": { "alternate_screen": "always" },
            "plugins": {
                "locale-default": { "enabled": true },
            },
        });
        let mut t = Term::with(json!([]), config, 110, 50).await;
        global(&t.vt.host, "LLM", t.vt.host.service_table("llm").unwrap());
        exec(
            &t.vt.host,
            r#"
            LLM:register_provider({
                provider = "barecfg",
                label = "BareCfg",
                is_configured = function() return true end,
                models = { { model_id = "m1", name = "M1" } },
                stream = function() end,
            })
            LLM:register_provider({
                provider = "needlogin",
                label = "NeedLogin",
                api_key_env = "MARE_TEST_NEED_LOGIN_KEY",
                is_configured = function() return false end,
                models = { { model_id = "m2", name = "M2" } },
                stream = function() end,
            })
            "#,
        )
        .await;

        // 6. usage 1h cache write wording
        let usage_1h: String = eval(&t.vt.host, r#"return mare.i18n.t("usage", " ({n} 1h)", { n = "12" })"#).await;
        assert_eq!(usage_1h, "（其中 1 小时 12）");

        // 1. /status logins: bare `configured` and login hint
        t.submit("/status").await;
        t.until("status overlay", |s| s.contains("登录状态") && s.contains("barecfg")).await;
        let status_screen = t.screen();
        assert!(
            status_screen.contains("barecfg：已配置") && !status_screen.contains("barecfg: configured"),
            "bare configured line must be translated:\n{status_screen}"
        );
        assert!(
            status_screen.contains("anthropic：未登录 — 运行 /login anthropic 或设置 ANTHROPIC_API_KEY")
                && status_screen.contains("needlogin：未登录 — 运行 /login needlogin"),
            "login hint must be translated:\n{status_screen}"
        );
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("status closed", |s| !s.contains("登录状态")).await;

        // 2. /doctor TUI check names and fixed sentences
        t.submit("/doctor").await;
        t.until("doctor overlay", |s| s.contains("诊断") && s.contains("插件名称")).await;
        let doc_screen = t.screen();
        assert!(
            doc_screen.contains("凭据来源")
                && doc_screen.contains("技能")
                && doc_screen.contains("包锁")
                && doc_screen.contains("无重名"),
            "doctor plugin checks must be translated:\n{doc_screen}"
        );
        assert!(
            !doc_screen.contains("credential sources")
                && !doc_screen.contains("package lock")
                && !doc_screen.contains("plugin names")
                && !doc_screen.contains("no duplicate names"),
            "doctor TUI must not leak English check labels:\n{doc_screen}"
        );
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("doctor closed", |s| !s.contains("插件名称")).await;

        // 3. /clone in an empty session translates the fixed fork refusal
        t.submit("/clone").await;
        t.until("clone refusal", |s| s.contains("无法分叉：源会话没有已记录的完成回合")).await;
        assert!(
            !t.screen().contains("Cannot fork: source has no recorded completed turn"),
            "clone refusal must not leak raw English:\n{}",
            t.screen()
        );

        // 4. /model nope/x wraps service error in a translated sentence
        t.submit("/model nope/x").await;
        t.until("model error toast", |s| s.contains("模型选择失败：")).await;

        // 5. /theme and /language translate `builtin` origin label
        t.submit("/theme").await;
        t.until("theme picker", |s| s.contains("主题") && s.contains("内置")).await;
        assert!(!t.screen().contains("· builtin"), "theme origin must be translated:\n{}", t.screen());
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("theme closed", |s| !s.contains("跟随终端背景")).await;

        t.submit("/language").await;
        t.until("language picker", |s| s.contains("语言") && s.contains("内置")).await;
        assert!(!t.screen().contains("· builtin"), "language origin must be translated:\n{}", t.screen());
        t.key(KeyCode::Escape, Modifiers::NONE);
    })
    .await
}

/// P6: `commands.list` / `commands.get` translate a plugin's description in the owner's namespace
/// at read time, leave RPC-registered commands untouched, and emit `commands/changed` on
/// `locale/changed`.
#[tokio::test]
async fn commands_list_translates_by_owner_leaves_rpc_alone_and_emits_changed_on_locale_switch() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("cmdowner.lua"),
            r#"return {
                name = "cmdowner",
                inject = { "commands" },
                apply = function(ctx)
                    mare.i18n.register("cmdowner", "ja", { ["Owner command desc"] = "SENTINEL_CMD_JA" })
                    ctx.commands:register("owncmd", {
                        description = "Owner command desc",
                        run = function() end,
                    })
                end,
            }"#,
        )
        .unwrap();
        let h = env
            .host()
            .builtins(&["commands", "locale-default"])
            .user_plugins()
            .config(json!({ "locale": "en" }))
            .no_session()
            .build()
            .await;
        exec(
            &h,
            r#"
            CHANGED = 0
            mare.on("commands/changed", function() CHANGED = CHANGED + 1 end)
            "#,
        )
        .await;
        global(&h, "CMDS", h.service_table("commands").unwrap());
        let en_desc: String = eval(&h, "return CMDS:get('owncmd').description").await;
        assert_eq!(en_desc, "Owner command desc");

        // Also register an RPC-named command via a synthetic fiber name starting with `rpc:`.
        // Note: commands.registry checks caller.fiber.name prefix `rpc:`.
        exec(
            &h,
            r#"
            local fake_ctx = {
                fiber = { name = "rpc:test" },
                effect = function(_, fn) fn() return function() end end,
            }
            CMDS.register({ ctx = fake_ctx }, "rpccmd", {
                description = "Owner command desc",
                run = function() end,
            })
            mare.i18n.register("rpc:test", "ja", { ["Owner command desc"] = "SHOULD_NOT_APPEAR" })
            "#,
        )
        .await;

        let before: i64 = eval(&h, "return CHANGED").await;
        exec(&h, "mare.o.locale = 'ja'").await;
        wait_until(10, "commands/changed after ja switch", || async {
            eval::<i64>(&h, "return CHANGED").await > before
                && eval::<String>(&h, "return mare.i18n.locale()").await == "ja"
        })
        .await;

        let got_json: String = eval(
            &h,
            r#"
            local by = {}
            for _, c in ipairs(CMDS:list().data) do
                by[c.name] = c.description
            end
            return mare.json.encode({ own_list = by.owncmd, own_get = CMDS:get('owncmd').description, rpc = by.rpccmd })
            "#,
        )
        .await;
        let got: Value = serde_json::from_str(&got_json).unwrap();
        assert_eq!(got["own_list"], "SENTINEL_CMD_JA");
        assert_eq!(got["own_get"], "SENTINEL_CMD_JA");
        assert_eq!(got["rpc"], "Owner command desc", "RPC command must keep its own text");

        let before_en: i64 = eval(&h, "return CHANGED").await;
        exec(&h, "mare.o.locale = 'en'").await;
        wait_until(10, "commands/changed after en switch", || async {
            eval::<i64>(&h, "return CHANGED").await > before_en
                && eval::<String>(&h, "return mare.i18n.locale()").await == "en"
        })
        .await;
        assert_eq!(eval::<String>(&h, "return CMDS:get('owncmd').description").await, "Owner command desc");
        h.shutdown().await;
    })
    .await
}

/// P6: `ui.select` items accept `search` for matching English text without drawing it.
#[tokio::test]
async fn ui_select_search_matches_hidden_text_without_drawing_it() {
    crate::suite::tui::local(async {
        let mut t = Term::new(json!([]), 100, 24).await;
        exec(
            &t.vt.host,
            r#"
            local task = mare.task.spawn(function()
                SELECTED = mare.ui.select({
                    title = "Pick",
                    items = {
                        { label = "alpha", detail = "日本語ラベル", search = "HIDDEN_TOKEN_ONE" },
                        { label = "beta", detail = "別の項目", search = "HIDDEN_TOKEN_TWO" },
                    },
                })
            end)
            "#,
        )
        .await;
        t.until("select open", |s| s.contains("日本語ラベル") && s.contains("別の項目")).await;
        let open_screen = t.screen();
        assert!(!open_screen.contains("HIDDEN_TOKEN_"), "search text must never be drawn:\n{open_screen}");
        t.vt.type_str("HIDDEN_TOKEN_TWO");
        t.until("filtered to beta", |s| s.contains("beta") && !s.contains("alpha")).await;
        let filtered_screen = t.screen();
        let row_lines: Vec<&str> = filtered_screen.lines().filter(|l| l.contains("beta")).collect();
        assert!(!row_lines.is_empty(), "beta row must be visible:\n{filtered_screen}");
        assert!(
            row_lines.iter().all(|l| !l.contains("HIDDEN_TOKEN_TWO")),
            "search field text must not leak into rows:\n{filtered_screen}"
        );
        t.key(KeyCode::Enter, Modifiers::NONE);
        wait_until(5, "select answered", || async {
            eval::<Option<i64>>(&t.vt.host, "return SELECTED").await == Some(2)
        })
        .await;
    })
    .await
}

/// P6: switching the language refreshes an open `/` completion popup, and `/config` / `?` key help
/// translate registry descriptions on read while keeping `mare.config_describe` English.
#[tokio::test]
async fn language_switch_refreshes_open_completion_and_registry_views() {
    crate::suite::tui::local(async {
        let config = json!({
            "locale": "en",
            "plugins": {
                "locale-default": { "enabled": true },
            },
        });
        let mut t = Term::with(json!([]), config, 100, 30).await;
        // Open completion popup in English.
        t.vt.type_str("/help");
        t.until("english completion", |s| s.contains("Show commands and keyboard shortcuts")).await;

        // Switch locale live while the completion popup is open (no extra keystroke).
        exec(&t.vt.host, "mare.o.locale = 'ja'").await;
        wait_until(5, "ja active", || async { eval::<String>(&t.vt.host, "return mare.i18n.locale()").await == "ja" })
            .await;
        let ja_help: String =
            eval(&t.vt.host, "return mare.i18n.t('commands', 'Show commands and keyboard shortcuts')").await;
        assert_ne!(ja_help, "Show commands and keyboard shortcuts");
        t.until("ja completion", |s| s.contains(&ja_help)).await;

        // Switch back to English and verify exact restoration.
        exec(&t.vt.host, "mare.o.locale = 'en'").await;
        t.until("restored en completion", |s| s.contains("Show commands and keyboard shortcuts")).await;

        // Leave completion, switch to ja, check /config translates preview but keeps config_describe English.
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Char('u'), Modifiers::CONTROL);
        exec(&t.vt.host, "mare.o.locale = 'ja'").await;
        wait_until(5, "ja active", || async { eval::<String>(&t.vt.host, "return mare.i18n.locale()").await == "ja" })
            .await;

        let en_cfg_desc: String = eval(&t.vt.host, "return mare.config_describe({'locale'}).locale.description").await;
        assert!(en_cfg_desc.starts_with("interface language:"), "config_describe must stay English: {en_cfg_desc}");

        // Model-facing helpers stay English while user-facing opt-in translates.
        let report_json: String = eval(
            &t.vt.host,
            r#"
            local rr = require("mare_lib.reload_report")
            local ee = require("mare_lib.env_error")
            return mare.json.encode({
                rr_model = rr.format_plugin_failure("demo", true, "boom"),
                rr_user = rr.format_plugin_failure("demo", true, "boom", true),
                ee_model = ee("prod", "down", "ENV_NOT_DECLARED", { audience = "model" }),
                ee_log = ee("prod", "down", "ENV_NOT_DECLARED", { audience = "user" }),
                ee_user = ee("prod", "down", "ENV_NOT_DECLARED", { audience = "user", translate = true }),
            })
            "#,
        )
        .await;
        let report_cmp: Value = serde_json::from_str(&report_json).unwrap();
        assert_eq!(report_cmp["rr_model"], "demo reload failed (previous version stays active): boom");
        assert_ne!(report_cmp["rr_user"], report_cmp["rr_model"]);
        assert!(report_cmp["rr_user"].as_str().unwrap().contains("demo"));
        assert!(report_cmp["ee_model"].as_str().unwrap().starts_with("This session is bound to prod"));
        assert!(report_cmp["ee_log"].as_str().unwrap().starts_with("Environment prod is no longer configured."));
        assert_ne!(report_cmp["ee_user"], report_cmp["ee_log"]);
        assert!(report_cmp["ee_user"].as_str().unwrap().contains("prod"));
    })
    .await
}
