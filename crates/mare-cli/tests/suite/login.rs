//! login and provider management — logout removes every credential of a provider
//! and revokes the ChatGPT token, the /logout picker, device-code login, per-provider settings
//! (retries, headers, query parameters), /model grouped by credentials, aliases, fallback models,
//! the first-run trigger, refresh failure classification, corrupt state files and `mare login`.

use std::sync::Arc;

use crate::common::*;
use mare_host::Host;
use serde_json::{Value, json};

/// access token whose claims carry the ChatGPT account id; id token with an e-mail
const ACCESS: &str =
    "eyJhbGciOiAibm9uZSJ9.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOiB7ImNoYXRncHRfYWNjb3VudF9pZCI6ICJhY2N0LTEifX0.sig";
const ID_TOKEN: &str = "eyJlbWFpbCI6ICJhbGljZUBleGFtcGxlLmNvbSJ9.eyJlbWFpbCI6ICJhbGljZUBleGFtcGxlLmNvbSJ9.sig";

async fn host(env: &TestEnv, server: &MockServer, extra: Value) -> Arc<Host> {
    let base = &server.base;
    let h = env
        .host()
        .config(json!({
            "providers": { "deepseek": { "base_url": format!("{base}/compat") } },
            "plugins": {
                "provider-openai": {
                    "base_url": format!("{base}/openai"),
                    "codex_base_url": format!("{base}/codex"),
                    "auth_base_url": format!("{base}/auth"),
                    "transport": "http",
                },
                "provider-anthropic": { "base_url": format!("{base}/anthropic") },
                "provider-google": { "base_url": format!("{base}/google") },
                "llm": { "retry_base_ms": 1 },
            },
        }))
        .config(extra)
        .no_session()
        .build()
        .await;
    global(&h, "LLM", h.service_table("llm").unwrap());
    h
}

const BOTH_LOGINS: &str = r#"
mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1,
  ["openai-codex"] = { type = "oauth", access = "acc", refresh = "ref-1", expires = 0, account_id = "acct" },
  openai = { type = "api_key", key = "sk-stored-0000000000" },
  anthropic = { type = "api_key", key = "sk-ant-stored-000000" },
}), { mode = 384 })"#;

/// `/logout openai` also removes the ChatGPT login stored under `openai-codex`, revoking its
/// refresh token first; other providers' credentials stay.
#[tokio::test]
async fn logout_removes_every_credential_of_the_provider_and_revokes_the_token() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/auth/oauth/revoke", vec![Resp::status(200, "{}")]);
        let h = host(&env, &server, json!({})).await;
        exec(&h, BOTH_LOGINS).await;
        let (removed, left): (String, String) = eval(
            &h,
            r#"local r = LLM:logout("openai")
               table.sort(r.removed)
               local t = mare.json.decode(mare.fs.read(mare.paths.auth))
               local keys = {}
               for k in pairs(t) do keys[#keys + 1] = k end
               table.sort(keys)
               return table.concat(r.removed, ","), table.concat(keys, ",")"#,
        )
        .await;
        assert_eq!(removed, "openai,openai-codex");
        assert_eq!(left, "anthropic,version", "another provider's key and the file version stay");
        let revoke = server.requests().into_iter().find(|r| r.path.starts_with("/auth/oauth/revoke")).unwrap();
        let body = revoke.json();
        assert_eq!(body["token"], "ref-1");
        assert_eq!(body["token_type_hint"], "refresh_token");
        h.shutdown().await;
    })
    .await
}

/// A revoke that fails doesn't keep the login (best effort).
#[tokio::test]
async fn a_failed_revoke_still_logs_out() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/auth/oauth/revoke", vec![Resp::status(500, "{}")]);
        let h = host(&env, &server, json!({})).await;
        exec(&h, BOTH_LOGINS).await;
        let (warnings, gone): (i64, bool) = eval(
            &h,
            r#"local r = LLM:logout("openai")
               return #r.warnings, LLM:auth_get("openai-codex") == nil"#,
        )
        .await;
        assert_eq!((warnings, gone), (1, true));
        h.shutdown().await;
    })
    .await
}

/// `/logout` without a provider: a picker of the providers with stored credentials.
#[tokio::test]
async fn logout_without_a_provider_opens_a_picker_of_the_logged_in_ones() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/auth/oauth/revoke", vec![Resp::status(200, "{}")]);
        let h = host(&env, &server, json!({})).await;
        exec(&h, BOTH_LOGINS).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"mare.ui.connected = function() return true end
               PICKED = nil
               mare.ui.select = function(t)
                 local labels = {}
                 for _, it in ipairs(t.items) do labels[#labels + 1] = it.label end
                 PICKED = table.concat(labels, ",")
                 for i, it in ipairs(t.items) do if it.label == "anthropic" then return i end end
               end
               CM:run("/logout")"#,
        )
        .await;
        wait_until(WAIT_SECS, "the anthropic logout", || {
            let h = h.clone();
            async move { eval::<bool>(&h, r#"return LLM:auth_get("anthropic") == nil"#).await }
        })
        .await;
        let (picked, codex): (String, bool) = eval(&h, r#"return PICKED, LLM:auth_get("openai-codex") ~= nil"#).await;
        assert_eq!(picked, "anthropic,openai");
        assert!(codex, "only the picked provider is logged out");
        h.shutdown().await;
    })
    .await
}

/// Device-code login: user code, a pending poll, then the code
/// exchange with the device redirect URI; the login is stored with the account and e-mail.
#[tokio::test]
async fn device_code_login_polls_until_approved_and_stores_the_login() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/auth/api/accounts/deviceauth/usercode",
            vec![Resp::status(200, r#"{"device_auth_id":"dev-1","user_code":"ABCD-EFGH","interval":"1"}"#)],
        );
        server.route(
            "/auth/api/accounts/deviceauth/token",
            vec![
                Resp::status(403, "{}"),
                Resp::status(200, r#"{"authorization_code":"auth-code","code_challenge":"c","code_verifier":"ver"}"#),
            ],
        );
        server.route(
            "/auth/oauth/token",
            vec![Resp::status(
                200,
                format!(r#"{{"access_token":"{ACCESS}","id_token":"{ID_TOKEN}","refresh_token":"r1","expires_in":3600}}"#),
            )],
        );
        let h = host(&env, &server, json!({})).await;
        let said: String = eval(
            &h,
            r#"local said = {}
               LLM:login("openai", { method = "device", say = function(t) said[#said + 1] = t end, ask = function() end })
               return table.concat(said, "\n")"#,
        )
        .await;
        assert!(said.contains("ABCD-EFGH") && said.contains("/auth/codex/device"), "{said}");
        assert_eq!(server.count("/auth/api/accounts/deviceauth/token"), 2, "one pending poll, then approved");
        let tok = server.requests().into_iter().find(|r| r.path.starts_with("/auth/oauth/token")).unwrap();
        assert!(tok.body.contains("code=auth-code") && tok.body.contains("code_verifier=ver"), "{}", tok.body);
        assert!(tok.body.contains("deviceauth%2Fcallback"), "the device redirect URI: {}", tok.body);
        let (acct, status): (String, String) = eval(
            &h,
            r#"local a = LLM:auth_get("openai-codex")
               local lines = {}
               for _, l in ipairs(LLM:status_lines()) do lines[#lines + 1] = l.text end
               return a.account_id, table.concat(lines, "\n")"#,
        )
        .await;
        assert_eq!(acct, "acct-1");
        assert!(status.contains("openai: ChatGPT (al***@example.com"), "{status}");
        h.shutdown().await;
    })
    .await
}

/// `/status` / `mare login status` / doctor name the sources a stored login overrides.
#[tokio::test]
async fn status_lists_overridden_sources_with_a_warning() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENAI_API_KEY", "sk-env-1111111111111");
        let server = MockServer::start().await;
        let h = host(&env, &server, json!({})).await;
        exec(&h, BOTH_LOGINS).await;
        let lines: String = eval(
            &h,
            r#"local out = {}
               for _, l in ipairs(LLM:status_lines()) do out[#out + 1] = (l.warning and "W " or "") .. l.text end
               return table.concat(out, "\n")"#,
        )
        .await;
        assert!(lines.contains("openai: ChatGPT"), "{lines}");
        assert!(lines.contains("W   ⚠ openai also has auth.json, env OPENAI_API_KEY"), "{lines}");
        assert!(
            lines.contains("google: not logged in — run `printenv GEMINI_API_KEY | mare login google --with-api-key` or set GEMINI_API_KEY"),
            "{lines}"
        );
        assert!(!lines.contains("sk-env-1111111111111") && !lines.contains("sk-stored"), "secrets are masked: {lines}");
        h.shutdown().await;
    })
    .await
}

/// mare.provider{ retries, headers, query_params }: per provider, values from env / literal.
#[tokio::test]
async fn provider_settings_apply_per_provider() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("DEEPSEEK_API_KEY", "test-deepseek");
        env.set_var("MY_TENANT", "tenant-7");
        let server = MockServer::start().await;
        server.route("/compat", vec![Resp::status(500, r#"{"error":{"message":"boom"}}"#)]);
        let h = host(
            &env,
            &server,
            json!({ "providers": { "deepseek": {
                "retries": 0,
                "headers": { "x-tenant": "MY_TENANT", "x-fixed": "lit" },
                "query_params": { "api-version": "2025-01-01" },
            } } }),
        )
        .await;
        let err: String = eval(
            &h,
            r#"local m = LLM:resolve("deepseek/deepseek-flash")
               local r = LLM:stream({ model = m, messages = { { role = "user", content = { { type = "text", text = "hi" } } } } })
               return r.error"#,
        )
        .await;
        assert!(err.contains("boom"), "{err}");
        assert_eq!(server.count("/compat"), 1, "retries = 0: no retry");
        let r = &server.requests()[0];
        assert_eq!(r.header("x-tenant"), Some("tenant-7"));
        assert_eq!(r.header("x-fixed"), Some("lit"));
        assert!(r.path.contains("api-version=2025-01-01"), "{}", r.path);
        h.shutdown().await;
    })
    .await
}

/// Missing credentials in a headless run name `mare login` and the variable, not /login.
#[tokio::test]
async fn missing_credentials_say_how_to_log_in_headless() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = host(&env, &server, json!({ "providers": { "anthropic": { "login_hint": "ask IT for a key" } } })).await;
        let (g, a): (String, String) = eval(
            &h,
            r#"local function err(ref)
                 return LLM:stream({ model = LLM:resolve(ref), messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }).error
               end
               return err("google/gemini-4-argon"), err("anthropic/claude-sonnet-5-5")"#,
        )
        .await;
        assert!(
            g.contains("`printenv GEMINI_API_KEY | mare login google --with-api-key` or set GEMINI_API_KEY"),
            "{g}"
        );
        assert!(a.contains("ask IT for a key"), "login_hint: {a}");
        assert_eq!(server.requests().len(), 0, "nothing was sent");
        h.shutdown().await;
    })
    .await
}

/// /model lists the providers with credentials first; the rest are marked "needs login".
#[tokio::test]
async fn model_picker_groups_by_credentials() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("DEEPSEEK_API_KEY", "test-deepseek");
        let server = MockServer::start().await;
        let h = host(&env, &server, json!({})).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        let (first_needs, google_detail, deepseek_before_google): (i64, String, bool) = eval(
            &h,
            r#"mare.ui.connected = function() return true end
               local items
               mare.ui.select = function(t) items = t.items end
               CM:run("/model")
               local first_needs, gd, di, gi
               for i, it in ipairs(items) do
                 local needs = it.detail:find("needs login", 1, true) ~= nil or it.detail == "not configured"
                 if needs and not first_needs then first_needs = i end
                 local ref = it.label:match("(%S+)$")
                 if ref:find("^google/") then gd = gd or it.detail; gi = gi or i end
                 if ref:find("^deepseek/") then di = i end
               end
               -- nothing usable is listed after the first "needs login" entry
               for i = first_needs, #items do
                 assert(items[i].detail:find("needs login", 1, true) or items[i].detail == "not configured", items[i].label)
               end
               return first_needs, gd, di < gi"#,
        )
        .await;
        assert!(first_needs > 1);
        assert_eq!(google_detail, "needs login — /login google");
        assert!(deepseek_before_google);
        h.shutdown().await;
    })
    .await
}

/// Aliases: mare.model{ alias } and the built-in family names (newest of the family).
#[tokio::test]
async fn model_aliases_resolve() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = host(&env, &server, json!({ "model_aliases": { "fast": "deepseek/deepseek-flash" } })).await;
        let fast: String = eval(&h, r#"return LLM:resolve("fast").ref"#).await;
        assert_eq!(fast, "deepseek/deepseek-flash");
        // a family alias is the newest catalogue entry of that family (computed from the
        // catalogue here, so a new model never needs this test touched)
        let (ok, detail): (bool, String) = eval(
            &h,
            r###"local function key(id)
                 local k = {}
                 for n in id:gmatch("%d+") do if #n < 8 then k[#k + 1] = tonumber(n) end end
                 return k
               end
               local function newer(a, b)
                 local x, y = key(a), key(b)
                 for i = 1, math.max(#x, #y) do
                   if (x[i] or -1) ~= (y[i] or -1) then return (x[i] or -1) > (y[i] or -1) end
                 end
                 return false
               end
               for _, fam in ipairs({ "opus", "sonnet", "haiku" }) do
                 local got = LLM:resolve(fam).ref
                 local found = false
                 for _, m in ipairs(LLM:models()) do
                   if m.provider == "anthropic" and m.id:find(fam, 1, true) then
                     if m.ref == got then found = true end
                     if newer(m.id, got:match("[^/]+$")) then return false, fam .. ": " .. m.ref .. " is newer than " .. got end
                   end
                 end
                 if not found then return false, fam .. ": " .. got .. " is not an anthropic " .. fam end
               end
               return true, "ok""###,
        )
        .await;
        assert!(ok, "{detail}");
        h.shutdown().await;
    })
    .await
}

/// fallback_models: a missing model falls back to the next one; the answer says which.
#[tokio::test]
async fn fallback_models_answer_when_the_model_does_not_exist() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("ANTHROPIC_API_KEY", "test-anthropic");
        env.set_var("DEEPSEEK_API_KEY", "test-deepseek");
        let server = MockServer::start().await;
        server.route(
            "/anthropic",
            vec![Resp::status(404, r#"{"type":"error","error":{"type":"not_found_error","message":"model: claude-x"}}"#)],
        );
        server.route("/compat", vec![Resp::sse(fixture("openai-responses.sse"))]);
        let h = host(&env, &server, json!({ "fallback_models": ["fast", "deepseek/deepseek-flash"], "model_aliases": { "fast": "deepseek/deepseek-flash" } })).await;
        let (provider, from, events): (String, String, i64) = eval(
            &h,
            r#"local r = LLM:stream({ model = LLM:resolve("anthropic/claude-sonnet-5-5"), messages = { { role = "user", content = { { type = "text", text = "hi" } } } } })
               return r.provider_id, tostring(r.fallback_from), #(r.content or {})"#,
        )
        .await;
        assert_eq!(provider, "deepseek");
        assert_eq!(from, "anthropic/claude-sonnet-5-5");
        assert!(events > 0);
        assert_eq!(server.count("/compat"), 1, "the alias and the ref are the same model: tried once");
        h.shutdown().await;
    })
    .await
}

/// The first-run guide is needed whenever nothing is usable, init.lua or not.
#[tokio::test]
async fn onboarding_triggers_on_missing_credentials_not_on_a_missing_init_lua() {
    local(async {
        let mut env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), "-- exists\n").unwrap();
        let server = MockServer::start().await;
        let h = host(&env, &server, json!({ "model": "openai/gpt-6.1-terra" })).await;
        let none: bool = eval(&h, "return LLM:has_credentials()").await;
        assert!(!none, "no key anywhere (ollama needs none but isn't the current model): guide");
        h.shutdown().await;
        env.set_var("GEMINI_API_KEY", "g");
        let h = host(&env, &server, json!({})).await;
        assert!(eval::<bool>(&h, "return LLM:has_credentials()").await);
        h.shutdown().await;
    })
    .await
}

/// K4: refreshing a ChatGPT token: 401 / known codes are permanent (log in again), 429 / 5xx are
/// temporary and retried by the request.
#[tokio::test]
async fn refresh_failures_are_classified() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/auth/oauth/token",
            vec![
                Resp::status(429, r#"{"error":"slow_down"}"#),
                Resp::status(200, format!(r#"{{"access_token":"{ACCESS}","refresh_token":"r2","expires_in":3600}}"#)),
            ],
        );
        server.route("/codex", vec![Resp::sse(fixture("openai-responses.sse"))]);
        let h = host(&env, &server, json!({})).await;
        let ok: String = eval(
            &h,
            r#"mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1, ["openai-codex"] = { type = "oauth", access = "old", refresh = "r1", expires = 0, account_id = "acct-1" } }), { mode = 384 })
               local r = LLM:stream({ model = LLM:resolve("openai/gpt-6.1-terra"), messages = { { role = "user", content = { { type = "text", text = "hi" } } } } })
               return r.stop_reason"#,
        )
        .await;
        assert_ne!(ok, "error", "a 429 on refresh is retried");
        assert_eq!(server.count("/auth/oauth/token"), 2);
        h.shutdown().await;

        let server = MockServer::start().await;
        server.route("/auth/oauth/token", vec![Resp::status(400, r#"{"error":{"code":"refresh_token_reused"}}"#)]);
        let h = host(&env, &server, json!({})).await;
        let (kind, err): (String, String) = eval(
            &h,
            r#"mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1, ["openai-codex"] = { type = "oauth", access = "old", refresh = "r1", expires = 0, account_id = "acct-1" } }), { mode = 384 })
               local r = LLM:stream({ model = LLM:resolve("openai/gpt-6.1-terra"), messages = { { role = "user", content = { { type = "text", text = "hi" } } } } })
               return r.error_kind, r.error"#,
        )
        .await;
        assert_eq!(kind, "auth");
        assert!(err.contains("already used"), "{err}");
        assert_eq!(server.count("/auth/oauth/token"), 1, "permanent: not retried");
        h.shutdown().await;
    })
    .await
}

/// a ChatGPT token about to expire is refreshed before the prompt's first
/// request. A refresh that needs a new login refuses the prompt ("not sent", saying how to log
/// in) before anything goes to the model; a temporary failure is tried again before the prompt
/// (llm.prepare), which then goes out.
#[tokio::test]
async fn an_expired_login_is_refreshed_before_the_prompt_or_refuses_it() {
    local(async {
        let env = TestEnv::new().await;
        let expired = r#"mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1, ["openai-codex"] = { type = "oauth", access = "old", refresh = "r1", expires = 0, account_id = "acct-1" } }), { mode = 384 })"#;
        let model = json!({ "model": "openai/gpt-6.1-terra" });

        let server = MockServer::start().await;
        server.route("/auth/oauth/token", vec![Resp::status(400, r#"{"error":{"code":"refresh_token_reused"}}"#)]);
        server.route("/codex", vec![Resp::sse(fixture("openai-responses.sse"))]);
        let h = host(&env, &server, model.clone()).await;
        exec(&h, expired).await;
        let prompt = h.prompt("hello", json!({})).await.unwrap();
        assert_eq!(prompt["not_sent"], true, "{prompt}");
        let error = prompt["error"]["message"].as_str().unwrap();
        assert!(error.starts_with("model openai/gpt-6.1-terra: "), "{error}");
        assert!(error.contains("already used") && error.contains("`mare login openai`"), "{error}");
        assert_eq!(server.count("/codex"), 0, "nothing went to the model");
        h.shutdown().await;

        let server = MockServer::start().await;
        server.route(
            "/auth/oauth/token",
            vec![
                Resp::status(429, r#"{"error":"slow_down"}"#),
                Resp::status(200, format!(r#"{{"access_token":"{ACCESS}","refresh_token":"r2","expires_in":3600}}"#)),
            ],
        );
        server.route("/codex", vec![Resp::sse(fixture("openai-responses.sse"))]);
        // (the fixture asks for a tool on every turn: the run ends at the turn limit, so cap it low;
        // the default 200 turns take ~10 s idle and minutes on a starved box)
        let capped = json!({ "model": "openai/gpt-6.1-terra", "plugins": { "agent": { "max_turns": 2 } } });
        let h = host(&env, &server, capped).await;
        exec(&h, expired).await;
        let prompt = h.prompt("hello", json!({})).await.unwrap();
        assert!(prompt["not_sent"].is_null(), "a temporary failure doesn't refuse: {}", prompt["error"]);
        assert_eq!(server.count("/auth/oauth/token"), 2, "the 429 was tried again");
        assert!(server.count("/codex") >= 1, "the prompt went out");
        h.shutdown().await;
    })
    .await
}

/// K7: a corrupt state.json is never overwritten; a copy goes to state.json.bak.
#[tokio::test]
async fn a_corrupt_state_file_is_kept_and_backed_up() {
    local(async {
        let env = TestEnv::new().await;
        let state = env.home.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let h = env.host().faux(json!([])).no_session().build().await;
        std::fs::write(state.join("state.json"), "{\"model\": \"faux/echo\",").unwrap();
        global(&h, "LLM", h.service_table("llm").unwrap());
        let (ok, err): (bool, String) =
            eval(&h, r#"local ok, err = pcall(mare.state.set, "effort", "high") return ok, tostring(err)"#).await;
        assert!(!ok && err.contains("not overwritten"), "{err}");
        assert_eq!(std::fs::read_to_string(state.join("state.json")).unwrap(), "{\"model\": \"faux/echo\",");
        assert!(state.join("state.json.bak").exists());
        // a choice made meanwhile is not saved, and nothing breaks
        exec(&h, r#"LLM:set_effort("high")"#).await;
        assert_eq!(std::fs::read_to_string(state.join("state.json")).unwrap(), "{\"model\": \"faux/echo\",");
        h.shutdown().await;
        std::fs::write(state.join("state.json"), "{\"version\": 1, \"a\": 1}").unwrap();
        let h = env.host().faux(json!([])).no_session().build().await;
        let a: i64 = eval(&h, r#"mare.state.set("b", 2) local s = mare.state.read() return s.a + s.b"#).await;
        assert_eq!(a, 3, "update keeps the other keys");
        h.shutdown().await;
    })
    .await
}

/// `mare login <provider> --with-api-key` (key on stdin), `mare login status`, `mare logout`.
#[tokio::test]
async fn login_subcommands() {
    use std::io::Write;
    let env = TestEnv::new().await;
    let run = |args: &[&str], stdin: Option<&str>| {
        let mut c = mare_cmd();
        c.args(args)
            .current_dir(&env.cwd)
            .env("MARE_HOME", env.home.path())
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = ChildGroup::spawn(&mut c).unwrap();
        let mut sin = child.0.stdin.take().unwrap();
        if let Some(s) = stdin {
            sin.write_all(s.as_bytes()).unwrap();
        }
        drop(sin);
        let o = wait_output_timeout(child, DEFAULT_CMD_TIMEOUT);
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    let (code, out, err) = run(&["login", "anthropic", "--with-api-key"], Some("sk-ant-cli-0123456789\n"));
    assert_eq!(code, 0, "{out}\n{err}");
    let auth = std::fs::read_to_string(env.config_dir().join("auth.json")).unwrap();
    assert!(auth.contains("sk-ant-cli-0123456789"));
    let (code, out, err) = run(&["login", "status"], None);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("anthropic: API key (sk-…6789, auth.json)"), "{out}");
    let (code, _out, err) = run(&["login", "anthropic"], None);
    assert_eq!(code, 2, "an API key never comes from a visible prompt: {err}");
    assert!(err.contains("ANTHROPIC") || err.contains("printenv"), "{err}");
    let (code, out, err) = run(&["logout"], None);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("logged out of anthropic"), "{out}");
    assert!(!std::fs::read_to_string(env.config_dir().join("auth.json")).unwrap().contains("sk-ant"));
    assert_registered(env.home.path());
}

/// Non-openai providers declaring `oauth_key` receive `method = "auto"` on `mare login <provider>`
/// without a core provider-name special case.
#[tokio::test]
async fn login_cli_derives_auto_method_from_provider_oauth_declaration() {
    let env = TestEnv::new().await;
    let plugins = env.config_dir().join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("acme_oauth.lua"),
        r#"return {
  name = "acme-oauth",
  inject = { "llm" },
  apply = function(ctx)
    ctx.llm:register_provider({
      provider = "acme",
      label = "Acme",
      oauth_key = "acme-oauth",
      oauth_label = "Acme OAuth",
      login = function(lio)
        lio.say("acme-method=" .. tostring(lio.method))
      end,
    })
  end,
}"#,
    )
    .unwrap();
    let run = |args: &[&str]| {
        let mut c = mare_cmd();
        c.args(args)
            .current_dir(&env.cwd)
            .env("MARE_HOME", env.home.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let o = c.run_output();
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    let (code, out, err) = run(&["login", "acme"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("acme-method=auto"), "expected method=auto from oauth_key declaration, got: {out}");
    let (code, out, err) = run(&["login", "acme", "--oauth"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("acme-method=oauth"), "expected method=oauth from --oauth, got: {out}");
    let (code, out, err) = run(&["login"]);
    assert_eq!(code, 2, "bare non-TTY `mare login` without default model must exit 2: stdout={out}\nstderr={err}");
    assert!(
        err.contains("acme") && err.contains("openai") && err.contains("anthropic"),
        "expected login-capable providers list on stderr, got: stdout={out}\nstderr={err}"
    );
    assert!(
        !out.contains("acme-method=") && !err.contains("acme-method="),
        "bare `mare login` must not invoke a provider before resolution: {out}\n{err}"
    );
    let (code, _out, err) = run(&["login", "anthropic", "--device-auth"]);
    assert_eq!(code, 2, "unsupported method --device-auth on anthropic must exit 2 before login: {err}");
    assert!(
        err.contains("supported") && err.contains("api_key"),
        "expected supported methods in error on stderr: {err}"
    );
    let (code, _out, err) = run(&["login", "anthropic", "--oauth"]);
    assert_eq!(code, 2, "unsupported method --oauth on anthropic must exit 2 before login: {err}");
    assert!(
        err.contains("supported") && err.contains("api_key"),
        "expected supported methods in error on stderr: {err}"
    );
    let (code, out, err) = run(&["login", "acme", "--device-auth"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("acme-method=device"), "{out}");

    // With configured default model, bare `mare login` resolves that model's provider.
    std::fs::write(env.config_dir().join("init.lua"), r#"mare.setup { model = "acme/default-model" }"#).unwrap();
    std::fs::write(
        plugins.join("acme_oauth.lua"),
        r#"return {
  name = "acme-oauth",
  inject = { "llm" },
  apply = function(ctx)
    ctx.llm:register_provider({
      provider = "acme",
      label = "Acme",
      oauth_key = "acme-oauth",
      oauth_label = "Acme OAuth",
      models = { { model_id = "default-model" } },
      login = {
        methods = { "oauth", "device" },
        run = function(lio)
          lio.say("acme-method=" .. tostring(lio.method))
        end,
      },
    })
  end,
}"#,
    )
    .unwrap();
    let (code, out, err) = run(&["login"]);
    assert_eq!(code, 0, "bare `mare login` with configured default model must resolve provider: {out}\n{err}");
    assert!(
        out.contains("acme-method=oauth") || out.contains("acme-method=device"),
        "expected resolved concrete method for descriptor provider, got: {out}"
    );
    assert!(!out.contains("acme-method=auto"), "descriptor provider must never receive raw 'auto': {out}");
    std::fs::remove_file(env.config_dir().join("init.lua")).unwrap();

    // TTY --with-api-key hint must derive env/provider from provider declarations rather than hardcoding openai.
    local(async {
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
        global(&h, "LLM", h.service_table("llm").unwrap());
        let hint: String = eval(
            &h,
            r#"
        local req = { action = "login", provider = "anthropic", with_api_key_tty = true, say = function() end, code = 0 }
        C.cordis:get("bus"):emit_checked("login/cli", req)
        assert(req.code == 2, "expected exit code 2")
        return req.tty_hint
        "#,
        )
        .await;
        assert!(
            hint.contains("printenv ANTHROPIC_API_KEY | mare login anthropic --with-api-key"),
            "expected provider-derived TTY hint, got: {hint}"
        );
        h.shutdown().await;
    })
    .await;

    // Any error thrown by a login/cli listener must fail the CLI with non-zero exit code.
    std::fs::write(
        plugins.join("fail_cli.lua"),
        r#"return {
  name = "fail-cli",
  apply = function(ctx)
    ctx:on("login/cli", function() error("login listener boom") end)
  end,
}"#,
    )
    .unwrap();
    let (code, out, err) = run(&["login", "acme"]);
    assert_ne!(code, 0, "erroring login/cli handler must return non-zero exit code; stdout={out}\nstderr={err}");
}

/// mare.provider{ proxy }: the request goes through that proxy; NO_PROXY still applies
/// .
#[tokio::test]
async fn a_provider_proxy_is_used_and_no_proxy_still_applies() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("NO_PROXY", "127.0.0.1");
        let proxy = MockServer::start().await;
        proxy.route("http://", vec![Resp::status(200, r#"{"via":"proxy"}"#)]);
        let direct = MockServer::start().await;
        direct.route("/direct", vec![Resp::status(200, r#"{"via":"direct"}"#)]);
        let direct_port = direct.base.rsplit(':').next().unwrap();
        let h = env.host().no_session().build().await;
        global(&h, "P", proxy.base.as_str());
        global(&h, "PROXIED_URL", format!("http://localhost:{direct_port}/via-proxy"));
        global(&h, "DIRECT_URL", format!("http://127.0.0.1:{direct_port}/direct"));
        let (via_proxy, via_direct): (String, String) = eval(
            &h,
            r#"local r1 = mare.http.request({ url = PROXIED_URL, proxy = P, timeout_ms = 5000 })
               local r2 = mare.http.request({ url = DIRECT_URL, proxy = P, timeout_ms = 5000 })
               return r1:json().via, r2:json().via"#,
        )
        .await;
        assert_eq!(via_proxy, "proxy");
        assert_eq!(via_direct, "direct");
        let proxy_paths: Vec<String> = proxy.requests().into_iter().map(|r| r.path).collect();
        assert_eq!(proxy_paths, [format!("http://localhost:{direct_port}/via-proxy")]);
        let direct_paths: Vec<String> = direct.requests().into_iter().map(|r| r.path).collect();
        assert_eq!(direct_paths, ["/direct"]);
        h.shutdown().await;
    })
    .await
}

/// Cancelling OpenAI's login chooser, passing an unknown/legacy method, or returning `false`
/// from a provider `login.run` must fail and NEVER emit `llm/login`; `login/cli` on a TTY
/// opens a provider selector when no default model is configured.
#[tokio::test]
async fn login_cancel_unknown_method_and_tty_selector_contract() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
        global(&h, "LLM", h.service_table("llm").unwrap());
        let (cancel_ok, cancel_err, cancel_events, legacy_ok, legacy_err, tty_code, tty_method, tty_logged): (
            bool,
            String,
            i64,
            bool,
            String,
            i64,
            String,
            i64,
        ) = eval(
            &h,
            r#"
            local logged = 0
            C.cordis:on("llm/login", function() logged = logged + 1 end)

            local ok1, err1 = pcall(LLM.login, LLM, "openai", { choose = function() return nil end })
            local events_after_cancel = logged

            local ok2, err2 = pcall(LLM.login, LLM, "openai", { method = "chatgpt" })
            assert(logged == events_after_cancel, "legacy/unknown method must never emit llm/login")

            LLM:register_provider({
              provider = "tty-pick",
              label = "TTY Pick",
              login = {
                methods = { "oauth", "api_key" },
                run = function(lio)
                  picked_method = tostring(lio.method)
                end,
              },
            })
            LLM:register_provider({
              provider = "bad-login",
              login = { methods = {}, run = function() end },
            })
            assert(LLM:provider("bad-login") == nil, "empty login.methods must be rejected")

            LLM:register_provider({
              provider = "bad-login-2",
              login = { methods = { "oauth" }, run = "not-a-fn" },
            })
            assert(LLM:provider("bad-login-2") == nil, "non-function login.run must be rejected")

            LLM:register_provider({
              provider = "bad-login-sparse",
              login = { methods = { [1] = "oauth", [3] = "api_key" }, run = function() end },
            })
            assert(LLM:provider("bad-login-sparse") == nil, "sparse login.methods must be rejected")

            -- Descriptor advertising only {"oauth"} receives "oauth" (never raw "auto") on bare login.
            local oauth_only_method
            local reg_ok, reg_err = LLM:register_provider({
              provider = "oauth-only",
              label = "OAuth Only",
              login = {
                methods = { "oauth" },
                run = function(lio)
                  oauth_only_method = tostring(lio.method)
                end,
              },
            })
            assert(LLM:provider("oauth-only") ~= nil, "oauth-only must register: " .. tostring(reg_err))
            local bare_msgs = {}
            local bare_req = {
              action = "login",
              provider = "oauth-only",
              tty = false,
              say = function(s) bare_msgs[#bare_msgs + 1] = tostring(s) end,
              code = 0,
            }
            C.cordis:get("bus"):emit_checked("login/cli", bare_req)
            assert(bare_req.code == 0 and oauth_only_method == "oauth",
              ("bare CLI login on descriptor provider must resolve auto -> oauth, code=%s method=%s msgs=%s"):format(
                tostring(bare_req.code), tostring(oauth_only_method), table.concat(bare_msgs, "; ")
              ))

            -- Descriptor advertising only {"api_key"} receives method == "api_key" (never nil) with --with-api-key.
            local key_only_method
            local key_only_val
            assert(LLM:register_provider({
              provider = "key-only-desc",
              label = "Key Only Desc",
              login = {
                methods = { "api_key" },
                run = function(lio)
                  key_only_method = lio.method
                  key_only_val = lio.key
                end,
              },
            }))
            local key_req = {
              action = "login",
              provider = "key-only-desc",
              key = "sk-cli-desc-test",
              tty = false,
              say = function() end,
              code = 0,
            }
            C.cordis:get("bus"):emit_checked("login/cli", key_req)
            assert(key_req.code == 0 and key_only_method == "api_key" and key_only_val == "sk-cli-desc-test",
              ("with-api-key CLI login must pass method='api_key' and key, got code=%s method=%s"):format(
                tostring(key_req.code), tostring(key_only_method)
              ))

            local idx_picked
            local req = {
              action = "login",
              tty = true,
              say = function() end,
              ask = function(_title, _opts)
                local items_count = 0
                return idx_picked
              end,
              code = 0,
            }
            -- Determine index of tty-pick from login-capable providers list
            local n = 0
            for _, p in ipairs(LLM:providers()) do
              if p.login then
                n = n + 1
                if p.name == "tty-pick" then
                  idx_picked = tostring(n)
                end
              end
            end
            C.cordis:get("bus"):emit_checked("login/cli", req)
            return ok1, tostring(err1), events_after_cancel, ok2, tostring(err2), req.code, tostring(picked_method), logged
            "#,
        )
        .await;
        assert!(!cancel_ok, "dismissing chooser must fail: {cancel_err}");
        assert_eq!(cancel_events, 0, "dismissing chooser must never emit llm/login");
        assert!(!legacy_ok, "legacy 'chatgpt' method must be rejected: {legacy_err}");
        assert_eq!(tty_code, 0, "TTY provider selector must pick provider and succeed");
        assert_eq!(tty_method, "oauth", "descriptor provider must receive resolved method, not raw 'auto'");
        assert_eq!(tty_logged, 3, "only the valid logins emit llm/login");
        h.shutdown().await;
    })
    .await
}

/// Cancelling OpenAI device-code polling propagates cancellation immediately instead of falling back
/// to browser OAuth or emitting `llm/login`, and post-poll cancellation before `auth_set` writes no login.
#[tokio::test]
async fn device_code_cancel_does_not_fall_back_to_browser_or_emit_login() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/auth/api/accounts/deviceauth/usercode",
            vec![
                Resp::status(200, r#"{"device_auth_id":"dev-1","user_code":"ABCD-EFGH","interval":"5"}"#),
                Resp::status(200, r#"{"device_auth_id":"dev-2","user_code":"WXYZ-1234","interval":"1"}"#),
            ],
        );
        server.route(
            "/auth/api/accounts/deviceauth/token",
            vec![Resp::status(403, "{}"), Resp::status(200, r#"{"authorization_code":"ac-2","code_verifier":"cv-2"}"#)],
        );
        // Second attempt cancels deterministically once `/auth/oauth/token` exchange is reached,
        // holding a VALID token response so only cancellation can prevent credential write.
        let exchange_release = Arc::new(tokio::sync::Notify::new());
        server.route(
            "/auth/oauth/token",
            vec![
                Resp::status(
                    200,
                    format!(r#"{{"access_token":"{ACCESS}","id_token":"{ID_TOKEN}","refresh_token":"r-cancel","expires_in":3600}}"#),
                )
                .hold(exchange_release.clone()),
            ],
        );
        let h = host(&env, &server, json!({})).await;
        expose(&h);
        let (ok, err, logged, said): (bool, String, i64, String) = eval(
            &h,
            r#"
            local logged = 0
            local said = {}
            local say_seen = false
            C.cordis:on("llm/login", function() logged = logged + 1 end)
            local cancel = mare.task.token()
            mare.task.spawn(function()
              while not say_seen do
                mare.task.sleep(5)
              end
              mare.task.sleep(15)
              cancel:cancel()
            end)
            local ok, err = pcall(LLM.login, LLM, "openai", {
              method = "device",
              cancel = cancel,
              say = function(t)
                said[#said + 1] = tostring(t)
                say_seen = true
              end,
              ask = function() end,
            })
            return ok, tostring(err), logged, table.concat(said, "\n")
            "#,
        )
        .await;
        assert!(!ok, "cancelled device login must fail: {err}");
        assert!(err.to_lowercase().contains("cancel"), "expected cancellation error: {err}");
        assert_eq!(logged, 0, "cancelled device login must NEVER emit llm/login");
        assert!(
            !said.contains("falling back to the browser"),
            "must not fall back to browser login: err={err} said={said}"
        );
        assert!(!said.contains("/oauth/authorize"), "must not print browser OAuth URL: err={err} said={said}");
        assert!(
            said.contains("/codex/device"),
            "device flow itself ran before cancel: ok={ok} err={err} logged={logged} said={said}"
        );
        assert!(
            !server.requests().iter().any(|r| r.path.contains("/oauth/")),
            "browser OAuth / token exchange must not run on poll cancel: {:?}",
            server.requests()
        );

        // Second attempt: poll approves, exchange starts, cancel fires WHILE exchange is in flight.
        exec(
            &h,
            r#"
            CANCEL2 = mare.task.token()
            LOGIN2_DONE = false
            mare.task.spawn(function()
              LOGIN2_OK, LOGIN2_ERR = pcall(LLM.login, LLM, "openai", {
                method = "device",
                cancel = CANCEL2,
                say = function() end,
                ask = function() end,
              })
              LOGIN2_DONE = true
            end)
            "#,
        )
        .await;
        wait_until(5, "device login reached /auth/oauth/token exchange", || {
            let s = &server;
            async move { s.count("/auth/oauth/token") >= 1 }
        })
        .await;
        exec(&h, "CANCEL2:cancel()").await;
        exchange_release.notify_one();
        wait_until(5, "cancelled device exchange finished", || {
            let hc = h.clone();
            async move { eval::<bool>(&hc, "return LOGIN2_DONE == true").await }
        })
        .await;
        let (ok2, err2, stored): (bool, String, bool) =
            eval(&h, r#"return LOGIN2_OK == true, tostring(LOGIN2_ERR), LLM:auth_get("openai-codex") ~= nil"#).await;
        assert!(!ok2, "cancelled token exchange must fail: {err2}");
        assert!(err2.to_lowercase().contains("cancel"), "expected cancellation error: {err2}");
        assert!(!stored, "post-poll cancel during token exchange must NOT write openai-codex credential");
        h.shutdown().await;
    })
    .await
}

/// OpenAI login auto-selects device code when headless/SSH (and puts device code first in
/// the interactive picker), falls back to the second callback port when the first is busy, and
/// completes via pasted callback URL (rejecting a mismatched state).
#[tokio::test]
async fn openai_login_auto_selects_device_code_without_browser_and_supports_port_fallback_and_paste() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("SSH_CONNECTION", "10.0.0.1 55555 10.0.0.2 22");
        let server = MockServer::start().await;
        server.route(
            "/auth/api/accounts/deviceauth/usercode",
            vec![Resp::status(
                200,
                r#"{"device_auth_id":"dev-ssh","user_code":"SSH-CODE","interval":"0"}"#,
            )],
        );
        server.route(
            "/auth/api/accounts/deviceauth/token",
            vec![Resp::status(
                200,
                r#"{"authorization_code":"auth-ssh","code_verifier":"ver-ssh"}"#,
            )],
        );
        server.route(
            "/auth/oauth/token",
            vec![Resp::status(
                200,
                json!({
                    "access_token": ACCESS,
                    "refresh_token": "ref-ssh",
                    "expires_in": 3600,
                    "id_token": ID_TOKEN,
                })
                .to_string(),
            )],
        );

        // Hold port p1 busy so browser login must fall back to p2 (same mechanism as 1455 -> 1457).
        let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let p1 = occupied.local_addr().unwrap().port();
        let free_probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let p2 = free_probe.local_addr().unwrap().port();
        drop(free_probe);

        let h = host(
            &env,
            &server,
            json!({ "plugins": { "provider-openai": { "callback_ports": [p1, p2] } } }),
        )
        .await;

        // 1. Under SSH_CONNECTION, `method = "auto"` chooses device code automatically.
        let (first_choice, auto_acct): (String, String) = eval(
            &h,
            r#"local first_label = nil
               local ok_cancel = pcall(LLM.login, LLM, "openai", {
                 choose = function(_, items)
                   first_label = items[1] and items[1].label or ""
                   return nil
                 end,
               })
               assert(not ok_cancel)
               LLM:login("openai", { method = "auto", say = function() end, ask = function() end })
               return first_label, tostring((LLM:auth_get("openai-codex") or {}).account_id)"#,
        )
        .await;
        assert!(
            first_choice.contains("device code"),
            "SSH/headless picker must put device code first: {first_choice}"
        );
        assert_eq!(auto_acct, "acct-1");
        assert_eq!(server.count("/auth/api/accounts/deviceauth/usercode"), 1);

        // 2. Browser login falls back from busy p1 to p2 and accepts a pasted callback URL.
        let (bound_port_ok, paste_acct): (bool, String) = eval(
            &h,
            &format!(
                r#"mare.proc.open = function() end
                   LLM:logout("openai")
                   local url_seen = nil
                   LLM:login("openai", {{
                     method = "oauth",
                     say = function(msg) url_seen = tostring(msg) end,
                     ask = function()
                       local st = assert(url_seen:match("state=([^&%s]+)"))
                       return "http://127.0.0.1:{p2}/auth/callback?code=pasted-1&state=" .. st
                     end,
                   }})
                   local used_fallback = url_seen ~= nil and url_seen:find("127.0.0.1:{p2}/auth/callback", 1, true) ~= nil
                   return used_fallback, tostring((LLM:auth_get("openai-codex") or {{}}).account_id)"#
            ),
        )
        .await;
        assert!(bound_port_ok, "browser login must fall back from occupied {p1} to {p2}");
        assert_eq!(paste_acct, "acct-1");

        // 3. Pasted redirect URL with mismatched state is rejected.
        let mismatch_err: String = eval(
            &h,
            &format!(
                r#"local ok, err = pcall(LLM.login, LLM, "openai", {{
                     method = "oauth",
                     say = function() end,
                     ask = function()
                       return "http://127.0.0.1:{p2}/auth/callback?code=bad&state=wrong-state"
                     end,
                   }})
                   assert(not ok)
                   return type(err) == "table" and tostring(err.message) or tostring(err)"#
            ),
        )
        .await;
        assert!(mismatch_err.contains("state mismatch"), "{mismatch_err}");

        drop(occupied);
        h.shutdown().await;
    })
    .await
}

/// #560: OpenAI browser OAuth uses `http://127.0.0.1:<port>/auth/callback` (matching the
/// `127.0.0.1` loopback listener) in the authorize URL, user hints, and token exchange, while
/// preserving port fallback and completing via direct `127.0.0.1` callback request.
#[tokio::test]
async fn repro_560_openai_oauth_uses_127_0_0_1_redirect_matching_bound_listener() {
    local(async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/auth/oauth/token",
            vec![Resp::status(
                200,
                json!({
                    "access_token": ACCESS,
                    "refresh_token": "ref-loopback",
                    "expires_in": 3600,
                    "id_token": ID_TOKEN,
                })
                .to_string(),
            )],
        );

        let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let p1 = occupied.local_addr().unwrap().port();
        let free_probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let p2 = free_probe.local_addr().unwrap().port();
        drop(free_probe);

        let h = host(
            &env,
            &server,
            json!({ "plugins": { "provider-openai": { "callback_ports": [p1, p2] } } }),
        )
        .await;

        exec(
            &h,
            r#"
            OPENED_URL = nil
            SAID_MSG = nil
            PROMPT_PLACEHOLDER = nil
            LOGIN_DONE = false
            LOGIN_OK = false
            LOGIN_ERR = nil
            mare.proc.open = function(u) OPENED_URL = tostring(u) end
            mare.task.spawn(function()
              LOGIN_OK, LOGIN_ERR = pcall(LLM.login, LLM, "openai", {
                method = "oauth",
                say = function(msg) SAID_MSG = tostring(msg) end,
                ask = function(_prompt, opts)
                  PROMPT_PLACEHOLDER = opts and opts.placeholder or ""
                  -- Keep ask pending until the loopback HTTP callback wins task.select.
                  mare.task.sleep(5000)
                  return ""
                end,
              })
              LOGIN_DONE = true
            end)
            "#,
        )
        .await;

        wait_until(5, "openai oauth login opened browser URL", || {
            let hc = h.clone();
            async move { eval::<bool>(&hc, "return OPENED_URL ~= nil and SAID_MSG ~= nil").await }
        })
        .await;

        let (opened_url, said_msg, placeholder): (String, String, String) = eval(
            &h,
            "return tostring(OPENED_URL), tostring(SAID_MSG), tostring(PROMPT_PLACEHOLDER)",
        )
        .await;

        let expected_redirect = format!("http://127.0.0.1:{p2}/auth/callback");
        let parsed_auth = url::Url::parse(&opened_url).unwrap();
        let redirect_param = parsed_auth
            .query_pairs()
            .find_map(|(k, v)| (k == "redirect_uri").then(|| v.into_owned()))
            .unwrap();
        let state = parsed_auth
            .query_pairs()
            .find_map(|(k, v)| (k == "state").then(|| v.into_owned()))
            .unwrap();

        assert_eq!(
            redirect_param, expected_redirect,
            "#560 authorize redirect_uri must match bound 127.0.0.1:{p2} listener: {opened_url}"
        );
        assert!(
            said_msg.contains(&format!("{expected_redirect}?code=")),
            "#560 user hint must show 127.0.0.1 redirect URI: {said_msg}"
        );
        assert!(
            !said_msg.contains(&format!("localhost:{p2}")),
            "#560 user hint must not advertise localhost: {said_msg}"
        );
        assert!(
            placeholder.starts_with(&expected_redirect),
            "#560 input placeholder must use 127.0.0.1 redirect URI: {placeholder}"
        );

        // Deliver the browser callback directly to the bound 127.0.0.1:<p2> listener.
        let mut sock = tokio::net::TcpStream::connect(("127.0.0.1", p2)).await.unwrap();
        let req = format!(
            "GET /auth/callback?code=cb-code-1&state={state} HTTP/1.1\r\nHost: 127.0.0.1:{p2}\r\nConnection: close\r\n\r\n"
        );
        sock.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        sock.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");

        wait_until(5, "openai oauth login completed after callback", || {
            let hc = h.clone();
            async move { eval::<bool>(&hc, "return LOGIN_DONE == true").await }
        })
        .await;

        let (ok, err, acct): (bool, String, String) = eval(
            &h,
            r#"return LOGIN_OK == true, tostring(LOGIN_ERR), tostring((LLM:auth_get("openai-codex") or {}).account_id)"#,
        )
        .await;
        assert!(ok, "login must succeed: {err}");
        assert_eq!(acct, "acct-1");

        let tok = server.requests().into_iter().find(|r| r.path.starts_with("/auth/oauth/token")).unwrap();
        let form: std::collections::HashMap<String, String> =
            url::form_urlencoded::parse(tok.body.as_bytes()).into_owned().collect();
        assert_eq!(
            form.get("redirect_uri").map(String::as_str),
            Some(expected_redirect.as_str()),
            "#560 token exchange redirect_uri must match 127.0.0.1:{p2}: {}",
            tok.body
        );

        drop(occupied);
        h.shutdown().await;
    })
    .await
}

/// Provider header/query `{ cmd }` values: failures must not be cached permanently,
/// `refresh_interval_ms` must refresh expired values, and 401 must invalidate cached values.
#[tokio::test]
async fn provider_header_cmd_recovers_after_failure_refreshes_and_invalidates_on_401() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("DEEPSEEK_API_KEY", "test-deepseek");
        let server = MockServer::start().await;
        server.route(
            "/compat",
            vec![
                Resp::sse(fixture("openai-responses.sse")),
                Resp::sse(fixture("openai-responses.sse")),
                Resp::sse(fixture("openai-responses.sse")),
                Resp::status(401, r#"{"error":{"message":"expired token"}}"#),
                Resp::sse(fixture("openai-responses.sse")),
            ],
        );

        let counter_hdr = env.cwd.join("hdr-count.txt");
        let counter_q = env.cwd.join("qry-count.txt");
        let counter_401 = env.cwd.join("auth401-count.txt");
        let hdr_script = format!(
            "n=$(cat '{p}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{p}'; \
             if [ $n -eq 1 ]; then exit 1; fi; printf 'hdr-tok-%d' $n",
            p = counter_hdr.display()
        );
        let qry_script = format!(
            "n=$(cat '{p}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{p}'; \
             if [ $n -eq 1 ]; then exit 1; fi; printf 'qry-tok-%d' $n",
            p = counter_q.display()
        );
        let auth401_script = format!(
            "n=$(cat '{p}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{p}'; printf 'long-tok-%d' $n",
            p = counter_401.display()
        );

        let h = host(
            &env,
            &server,
            json!({ "providers": { "deepseek": {
                "retries": 0,
                "headers": {
                    "x-dyn": { "cmd": ["sh", "-c", hdr_script], "refresh_interval_ms": 200 },
                    "x-long": { "cmd": ["sh", "-c", auth401_script], "refresh_interval_ms": 60000 }
                },
                "query_params": {
                    "sig": { "cmd": ["sh", "-c", qry_script], "refresh_interval_ms": 200 }
                },
            } } }),
        )
        .await;

        let ok: bool = eval(
            &h,
            r#"local m = LLM:resolve("deepseek/deepseek-flash")
               local req = function()
                 return LLM:stream({ model = m, messages = { { role = "user", content = { { type = "text", text = "hi" } } } } })
               end
               -- 1st call: command fails (no header/query sent, must NOT permanently cache failure)
               assert(req().error == nil, "call 1")
               -- 2nd call: command succeeds -> produces hdr-tok-2 / qry-tok-2
               assert(req().error == nil, "call 2")
               -- 3rd call after refresh_interval_ms: re-runs command -> hdr-tok-3 / qry-tok-3
               mare.task.sleep(250)
               assert(req().error == nil, "call 3")
               -- 4th call: server returns 401 -> invalidates header/query cache (even 60s TTL) and retries
               assert(req().error == nil, "call 4 after 401 refresh")
               return true"#,
        )
        .await;
        assert!(ok);

        let reqs = server.requests();
        assert_eq!(reqs.len(), 5, "expected 5 requests (3 ok + 1 401 + 1 retry), got {}", reqs.len());
        assert_eq!(reqs[0].header("x-dyn"), None, "first call failed cmd should omit header");
        assert_eq!(reqs[1].header("x-dyn"), Some("hdr-tok-2"), "failed cmd must not be cached permanently");
        assert!(reqs[1].path.contains("sig=qry-tok-2"), "failed query cmd must not be cached permanently: {}", reqs[1].path);
        assert_eq!(reqs[2].header("x-dyn"), Some("hdr-tok-3"), "refresh_interval_ms must refresh header cmd");
        assert!(reqs[2].path.contains("sig=qry-tok-3"), "refresh_interval_ms must refresh query cmd: {}", reqs[2].path);
        assert_eq!(reqs[3].header("x-long"), Some("long-tok-1"), "long-TTL header stays cached before 401");
        assert_eq!(reqs[4].header("x-long"), Some("long-tok-2"), "401 must invalidate long-TTL header cmd cache");
        assert_ne!(reqs[3].header("x-dyn"), reqs[4].header("x-dyn"), "401 must refresh dynamic header cmd");
        assert_ne!(reqs[3].path, reqs[4].path, "401 must refresh dynamic query cmd");
        h.shutdown().await;
    })
    .await
}

/// Interactive API-key login does not print ambiguous shared-prefix advice into scrollback,
/// passes declared `key_prefixes` as transient input placeholder, warns only on real prefix
/// mismatches, and onboarding refreshes live `GET /models` before opening the default-model picker.
#[tokio::test]
async fn login_api_key_avoids_ambiguous_prefix_scrollback_and_onboarding_refreshes_live_models() {
    local(async {
        let mut env = TestEnv::new().await;
        for var in [
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "OPENCODE_API_KEY",
            "DEEPSEEK_API_KEY",
            "MOONSHOT_API_KEY",
            "KIMI_API_KEY",
            "OPENROUTER_API_KEY",
        ] {
            env.set_var(var, "");
        }
        let server = MockServer::start().await;
        server.route(
            "/compat/models",
            vec![
                Resp::status(200, r#"{"object":"list","data":[{"id":"deepseek-live-a"},{"id":"deepseek-live-b"}]}"#),
                Resp::status(200, r#"{"object":"list","data":[{"id":"deepseek-live-a"},{"id":"deepseek-live-b"}]}"#),
            ],
        );

        let h = host(&env, &server, json!({ "plugins": { "llm": { "catalog_refresh_ms": 0 } } })).await;

        let res_json: String = eval(
            &h,
            r#"
            -- 1. DeepSeek (no unique key_prefixes): no say() spam, secret=true, no placeholder.
            local ds_said, ds_secret, ds_placeholder = {}, false, "unset"
            LLM:login("deepseek", {
                method = "api_key",
                say = function(t) ds_said[#ds_said + 1] = t end,
                ask = function(_, opts)
                    ds_secret = opts.secret == true
                    ds_placeholder = opts.placeholder
                    return "sk-deepseek-test-123456"
                end,
            })
            LLM:logout("deepseek")

            -- 2. Anthropic (key_prefixes = { "sk-ant-api" }): placeholder is set; matching key emits no warning;
            -- non-matching key emits a clear warning; setup-token (`sk-ant-oat...`) is rejected without saving.
            local ant_ok_said, ant_placeholder = {}, nil
            LLM:login("anthropic", {
                method = "api_key",
                say = function(t) ant_ok_said[#ant_ok_said + 1] = t end,
                ask = function(_, opts)
                    ant_placeholder = opts.placeholder
                    return "sk-ant-api03-valid-123456"
                end,
            })
            LLM:logout("anthropic")

            local oat_secret = "sk-ant-oat01-setup-token-999999"
            local oat_ok, oat_err = pcall(function()
                LLM:login("anthropic", {
                    method = "api_key",
                    say = function() end,
                    ask = function() return oat_secret end,
                })
            end)
            local oat_saved = LLM:has_api_key("anthropic", {})

            local ant_bad_said = {}
            LLM:login("anthropic", {
                method = "api_key",
                say = function(t) ant_bad_said[#ant_bad_said + 1] = t end,
                ask = function() return "sk-not-anthropic-123456" end,
            })
            LLM:logout("anthropic")

            -- 3. Pasting an Anthropic key into DeepSeek emits a clear mismatch warning without leaking the key.
            local cross_said = {}
            local cross_secret = "sk-ant-api03-cross-provider-999999"
            LLM:login("deepseek", {
                method = "api_key",
                say = function(t) cross_said[#cross_said + 1] = t end,
                ask = function() return cross_secret end,
            })
            LLM:logout("deepseek")

            local oat_err_str = tostring(type(oat_err) == "table" and oat_err.message or oat_err)
            return mare.json.encode({
                ds_said = mare.json.array(ds_said),
                ds_secret = ds_secret,
                ds_placeholder = ds_placeholder or mare.json.null,
                ant_placeholder = ant_placeholder or mare.json.null,
                ant_ok_said = mare.json.array(ant_ok_said),
                oat_ok = oat_ok,
                oat_err = oat_err_str,
                oat_saved = oat_saved,
                oat_leaked = oat_err_str:find(oat_secret, 1, true) ~= nil,
                ant_bad_said = mare.json.array(ant_bad_said),
                cross_said = mare.json.array(cross_said),
                cross_leaked = table.concat(cross_said, " "):find(cross_secret, 1, true) ~= nil,
            })
            "#,
        )
        .await;
        let v: Value = serde_json::from_str(&res_json).unwrap();
        assert_eq!(v["ds_secret"], true, "{v}");
        assert_eq!(v["ds_placeholder"], Value::Null, "{v}");
        assert_eq!(v["ds_said"], json!([]), "normal deepseek login must not emit scrollback prefix text: {v}");
        assert_eq!(v["ant_placeholder"], "sk-ant-api...", "{v}");
        assert_eq!(v["ant_ok_said"], json!([]), "matching prefix must not emit scrollback warning: {v}");
        assert_eq!(v["oat_ok"], false, "setup-token sk-ant-oat must be rejected: {v}");
        assert_eq!(v["oat_saved"], false, "rejected setup-token must not be saved: {v}");
        assert_eq!(v["oat_leaked"], false, "setup-token error must not leak token: {v}");
        assert!(
            v["oat_err"].as_str().unwrap_or("").contains("setup-token"),
            "setup-token rejection must explain why: {v}"
        );
        assert!(
            v["ant_bad_said"].as_array().unwrap().iter().any(|s| s.as_str().unwrap_or("").contains("sk-ant-api")),
            "non-matching prefix must warn about expected prefix: {v}"
        );
        assert!(
            v["cross_said"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s.as_str().unwrap_or("").contains("anthropic") && s.as_str().unwrap_or("").contains("deepseek")),
            "cross-provider key must warn clearly: {v}"
        );
        assert_eq!(v["cross_leaked"], false, "{v}");
        h.shutdown().await;
        drop(env);

        // 4. Guided onboarding flow: after entering a DeepSeek key, no prefix text is printed to
        // scrollback and the Default model picker shows the live GET /models response (not seeds).
        let server2 = MockServer::start().await;
        server2.route(
            "/compat/models",
            vec![Resp::status(
                200,
                r#"{"object":"list","data":[{"id":"deepseek-live-a","name":"DeepSeek Live A"},{"id":"deepseek-live-b","name":"DeepSeek Live B"}]}"#,
            )],
        );
        let mut env2 = TestEnv::new().await;
        for var in [
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "OPENCODE_API_KEY",
            "DEEPSEEK_API_KEY",
            "MOONSHOT_API_KEY",
            "KIMI_API_KEY",
            "OPENROUTER_API_KEY",
        ] {
            env2.set_var(var, "");
        }
        let h2 = env2
            .host()
            .builtins(&["onboarding"])
            .config(json!({
                "model": "",
                "providers": { "deepseek": { "base_url": format!("{}/compat", server2.base) } },
                "plugins": {
                    "provider-faux": { "enabled": false },
                    "onboarding": { "enabled": true, "plugins": false },
                },
            }))
            .no_session()
            .build()
            .await;
        expose(&h2);
        global(&h2, "LLM", h2.service_table("llm").unwrap());
        assert!(!eval::<bool>(&h2, "return LLM:has_credentials()").await, "onboarding requires no credentials");

        exec(
            &h2,
            r#"
            mare.mode = "tui"
            mare.ui.connected = function() return true end
            _G.__printed = {}
            _G.__notified = {}
            _G.__picked_models = nil
            _G.__done = false
            mare.ui.print = function(node)
                _G.__printed[#_G.__printed + 1] = mare.json.encode(node)
            end
            mare.ui.notify = function(msg, lvl)
                _G.__notified[#_G.__notified + 1] = tostring(lvl) .. ":" .. tostring(msg)
            end
            mare.ui.input = function(opts)
                assert(opts.secret == true, "key input must be masked")
                return "sk-deepseek-onboard-123"
            end
            mare.ui.select = function(t)
                if t.title:find("pick a provider", 1, true) then
                    for i, it in ipairs(t.items) do
                        if it.label == "deepseek" then return i end
                    end
                    error("deepseek not in provider picker")
                elseif t.title == "Default model" then
                    local labels = {}
                    for _, it in ipairs(t.items) do labels[#labels + 1] = it.label end
                    _G.__picked_models = labels
                    _G.__done = true
                    return 1
                end
            end
            C.cordis:get("bus"):emit("ui/ready")
            "#,
        )
        .await;
        wait_until(10, "onboarding Default model picker", || {
            let h2 = h2.clone();
            async move { eval::<bool>(&h2, "return _G.__done == true").await }
        })
        .await;

        let (printed_json, picked_json, cur_ref): (String, String, String) = eval(
            &h2,
            r#"return mare.json.encode(mare.json.array(_G.__printed)),
                      mare.json.encode(mare.json.array(_G.__picked_models or {})),
                      (LLM:current() and LLM:current().ref) or "" "#,
        )
        .await;
        let printed: Vec<String> = serde_json::from_str(&printed_json).unwrap();
        let picked: Vec<String> = serde_json::from_str(&picked_json).unwrap();
        assert!(printed.is_empty(), "onboarding deepseek login must not print prefix text to scrollback: {printed:?}");
        assert_eq!(
            picked,
            vec!["deepseek-live-a", "deepseek-live-b"],
            "Default model picker must show live GET /models results, not offline seeds"
        );
        assert_eq!(cur_ref, "deepseek/deepseek-live-a");
        assert!(
            server2.count("/compat/models") >= 1,
            "onboarding foreground refresh must hit GET /models"
        );
        h2.shutdown().await;
    })
    .await
}

const KEY_VARS: [&str; 9] = [
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OPENCODE_API_KEY",
    "DEEPSEEK_API_KEY",
    "MOONSHOT_API_KEY",
    "KIMI_API_KEY",
    "OPENROUTER_API_KEY",
];

/// Esc (or Ctrl+C) at an API-key prompt cancels the login: the error keeps its code and says
/// `login cancelled` with `data.cancelled`, nothing is saved, and `/login` shows no error for it.
/// An empty key is still a failure.
#[tokio::test]
async fn cancelling_the_api_key_prompt_is_a_quiet_cancel() {
    local(async {
        let mut env = TestEnv::new().await;
        for var in KEY_VARS {
            env.set_var(var, "");
        }
        let server = MockServer::start().await;
        let h = host(&env, &server, json!({})).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        let res_json: String = eval(
            &h,
            r#"
            local function try(provider, ...)
                local answer = table.pack(...)
                local ok, err = pcall(function()
                    LLM:login(provider, {
                        method = "api_key",
                        say = function() end,
                        ask = function() return table.unpack(answer, 1, answer.n) end,
                    })
                end)
                return {
                    ok = ok,
                    code = type(err) == "table" and err.code or tostring(err),
                    message = type(err) == "table" and err.message or tostring(err),
                    cancelled = type(err) == "table" and type(err.data) == "table" and err.data.cancelled == true,
                    saved = LLM:has_api_key(provider, {}),
                }
            end
            return mare.json.encode({
                ds_cancelled = try("deepseek", nil, "cancelled"),
                ds_interrupted = try("deepseek", nil, "interrupted"),
                ds_empty = try("deepseek", ""),
                ant_cancelled = try("anthropic", nil, "cancelled"),
                ant_empty = try("anthropic", "  "),
            })
            "#,
        )
        .await;
        let v: Value = serde_json::from_str(&res_json).unwrap();
        for case in ["ds_cancelled", "ds_interrupted", "ant_cancelled"] {
            assert_eq!(
                v[case],
                json!({ "ok": false, "code": "llm.login_failed", "message": "login cancelled", "cancelled": true, "saved": false }),
                "{case}: {v}"
            );
        }
        for case in ["ds_empty", "ant_empty"] {
            assert_eq!(
                v[case],
                json!({ "ok": false, "code": "llm.login_failed", "message": "no API key given", "cancelled": false, "saved": false }),
                "{case}: {v}"
            );
        }

        // /login: a cancelled prompt shows nothing; an empty key still shows the failure.
        exec(
            &h,
            r#"
            mare.ui.connected = function() return true end
            _G.__notified, _G.__asked = {}, 0
            _G.__answer = { n = 2, nil, "cancelled" }
            mare.ui.notify = function(msg, lvl)
                _G.__notified[#_G.__notified + 1] = tostring(lvl) .. ":" .. tostring(msg)
            end
            mare.ui.input = function()
                _G.__asked = _G.__asked + 1
                return table.unpack(_G.__answer, 1, _G.__answer.n)
            end
            CM:run("/login deepseek")
            "#,
        )
        .await;
        wait_until(10, "/login key prompt", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return _G.__asked == 1").await }
        })
        .await;
        exec(&h, r#"_G.__answer = { n = 1, "" }; CM:run("/login deepseek")"#).await;
        wait_until(10, "/login failure notice", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #_G.__notified > 0").await }
        })
        .await;
        let notified: String = eval(&h, "return mare.json.encode(mare.json.array(_G.__notified))").await;
        assert_eq!(serde_json::from_str::<Value>(&notified).unwrap(), json!(["error:Login failed: no API key given"]));
        h.shutdown().await;
    })
    .await
}

/// The welcome flow treats Esc at the key prompt as a skip (no toast) and shows other login
/// failures by their message, without the internal error code.
#[tokio::test]
async fn onboarding_key_prompt_cancel_is_quiet_and_failures_show_no_error_code() {
    local(async {
        let mut env = TestEnv::new().await;
        for var in KEY_VARS {
            env.set_var(var, "");
        }
        let h = env
            .host()
            .builtins(&["onboarding"])
            .config(json!({
                "model": "",
                "plugins": {
                    "provider-faux": { "enabled": false },
                    "onboarding": { "enabled": true, "plugins": false },
                },
            }))
            .no_session()
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"
            mare.mode = "tui"
            mare.ui.connected = function() return true end
            _G.__notified, _G.__asked = {}, 0
            _G.__answer = { n = 2, nil, "cancelled" }
            mare.ui.print = function() end
            mare.ui.notify = function(msg, lvl)
                _G.__notified[#_G.__notified + 1] = tostring(lvl) .. ":" .. tostring(msg)
            end
            mare.ui.input = function()
                _G.__asked = _G.__asked + 1
                return table.unpack(_G.__answer, 1, _G.__answer.n)
            end
            mare.ui.select = function(t)
                for i, it in ipairs(t.items) do
                    if it.label == "deepseek" then return i end
                end
                error("deepseek not in provider picker")
            end
            C.cordis:get("bus"):emit("ui/ready")
            "#,
        )
        .await;
        wait_until(10, "onboarding key prompt", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return _G.__asked == 1").await }
        })
        .await;
        exec(&h, r#"_G.__answer = { n = 1, "" }; C.cordis:get("bus"):emit("ui/ready")"#).await;
        wait_until(10, "onboarding failure notice", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #_G.__notified > 0").await }
        })
        .await;
        let notified: String = eval(&h, "return mare.json.encode(mare.json.array(_G.__notified))").await;
        assert_eq!(
            serde_json::from_str::<Value>(&notified).unwrap(),
            json!(["error:Login failed: no API key given — try /login later"])
        );
        h.shutdown().await;
    })
    .await
}

/// Opening `/model` updates the open picker in place when `llm/providers-changed` fires after a
/// catalog refresh, and selecting the newly added item switches to that live model.
#[tokio::test]
async fn model_picker_updates_in_place_when_catalog_refreshes() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("DEEPSEEK_API_KEY", "test-deepseek");
        let server = MockServer::start().await;
        server.route(
            "/compat/models",
            vec![Resp::status(200, r#"{"object":"list","data":[{"id":"deepseek-flash"},{"id":"deepseek-live-new"}]}"#)],
        );
        let h = host(&env, &server, json!({ "plugins": { "llm": { "catalog_open_refresh_ms": 999999999 } } })).await;
        global(&h, "CM", h.service_table("commands").unwrap());

        let (initial_has_new, updated_has_new, selected_ref): (bool, bool, String) = eval(
            &h,
            r#"
            mare.ui.connected = function() return true end
            mare.ui.notify = function() end
            local initial_has_new, updated_has_new = false, false
            mare.ui.select = function(opts)
                local cur_items = opts.items
                for _, it in ipairs(cur_items) do
                    if it.item_id == "deepseek/deepseek-live-new" then initial_has_new = true end
                end
                local open = true
                local handle = {
                    is_open = function() return open end,
                    update = function(_, next_items)
                        cur_items = next_items
                        return true
                    end,
                }
                if opts.on_open then opts.on_open(handle) end
                -- Simulate background refresh finishing while the picker is open.
                LLM:refresh_catalog({ name = "deepseek", force = true })
                local pick_idx
                for i, it in ipairs(cur_items) do
                    if it.item_id == "deepseek/deepseek-live-new" then
                        updated_has_new = true
                        pick_idx = i
                    end
                end
                open = false
                return pick_idx, 1, nil, "", pick_idx and cur_items[pick_idx].item_id or nil
            end
            CM:run("/model")
            local cur = LLM:current()
            return initial_has_new, updated_has_new, cur and cur.ref or ""
            "#,
        )
        .await;
        assert!(!initial_has_new, "newly listed model must not exist before refresh");
        assert!(updated_has_new, "open /model picker must update in place on llm/providers-changed");
        assert_eq!(selected_ref, "deepseek/deepseek-live-new");
        h.shutdown().await;
    })
    .await
}

/// Issue #275: Empty stored API keys in auth.json (`{"type":"api_key","key":""}`) must be treated
/// as unset across availability, status, and request preparation, with and without env fallback.
#[tokio::test]
async fn repro_275_empty_stored_api_key_treated_as_unset() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/openai", vec![Resp::sse(fixture("openai-responses.sse"))]);
        let h = host(&env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        // 1. Legacy auth.json with empty stored API key and NO env fallback.
        let no_env_json: String = eval(
            &h,
            r#"
            mare.fs.write(mare.paths.auth, mare.json.encode({
                version = 1,
                openai = { type = "api_key", key = "" },
            }), { mode = 384 })
            local k = LLM:api_key("openai", { "OPENAI_API_KEY" })
            local src = LLM:api_key_source("openai", { "OPENAI_API_KEY" })
            local has_key = LLM:has_api_key("openai", { "OPENAI_API_KEY" })
            local has_auth = LLM:has_auth("openai")
            local active = LLM:active_credential("openai", { "OPENAI_API_KEY" })
            local srcs = LLM:credential_sources("openai")
            return mare.json.encode({
                key = k == nil and mare.json.null or k,
                source = src == nil and mare.json.null or src,
                has_api_key = has_key,
                has_auth = has_auth,
                active = active == nil and mare.json.null or active,
                srcs = mare.json.array(srcs),
            })
            "#,
        )
        .await;
        let no_env: Value = serde_json::from_str(&no_env_json).unwrap();
        assert!(
            no_env["key"].is_null()
                && no_env["source"].is_null()
                && no_env["has_api_key"] == false
                && no_env["has_auth"] == false
                && no_env["active"].is_null()
                && no_env["srcs"].as_array().unwrap().is_empty(),
            "empty stored API key must be treated as unset without env fallback: {no_env}"
        );

        // 2. With OPENAI_API_KEY set: env fallback must win across availability, status, and request prep.
        env.set_var("OPENAI_API_KEY", "sk-env-fallback-275");
        let with_env_json: String = eval(
            &h,
            r#"
            local k = LLM:api_key("openai", { "OPENAI_API_KEY" })
            local src = LLM:api_key_source("openai", { "OPENAI_API_KEY" })
            local has_key = LLM:has_api_key("openai", { "OPENAI_API_KEY" })
            local has_auth = LLM:has_auth("openai")
            local active = LLM:active_credential("openai", { "OPENAI_API_KEY" })
            local openai_lines = {}
            for _, l in ipairs(LLM:status_lines()) do
                if l.provider == "openai" then
                    openai_lines[#openai_lines + 1] = l
                end
            end
            local m = assert(LLM:resolve("openai/gpt-6.1-terra"))
            local msg = LLM:stream({
                model = m,
                system = "S",
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            }, function() end)
            return mare.json.encode({
                key = k == nil and mare.json.null or k,
                source = src == nil and mare.json.null or src,
                has_api_key = has_key,
                has_auth = has_auth,
                active = active == nil and mare.json.null or active,
                openai_lines = mare.json.array(openai_lines),
                stop_reason = msg.stop_reason,
            })
            "#,
        )
        .await;
        h.shutdown().await;
        let with_env: Value = serde_json::from_str(&with_env_json).unwrap();
        assert_eq!(with_env["key"], "sk-env-fallback-275", "{with_env}");
        assert_eq!(with_env["source"], "env OPENAI_API_KEY", "{with_env}");
        assert_eq!(with_env["has_api_key"], true, "{with_env}");
        assert_eq!(with_env["has_auth"], false, "{with_env}");
        assert_eq!(with_env["active"]["source"], "env OPENAI_API_KEY", "{with_env}");
        let lines = with_env["openai_lines"].as_array().unwrap();
        assert!(!lines.is_empty(), "expected openai status line: {with_env}");
        assert!(
            lines
                .iter()
                .any(|l| l["logged_in"] == true && l["text"].as_str().unwrap_or("").contains("env OPENAI_API_KEY")),
            "expected openai status line showing env OPENAI_API_KEY: {lines:?}"
        );
        assert!(
            lines.iter().all(|l| l["warning"].is_null() && !l["text"].as_str().unwrap_or("").contains("auth.json")),
            "empty stored key must not appear as active auth.json or warn about overriding env: {lines:?}"
        );
        assert_ne!(with_env["stop_reason"], "error", "{with_env}");
        let req = server.requests().pop().expect("outgoing openai request");
        assert_eq!(req.header("authorization"), Some("Bearer sk-env-fallback-275"));
    })
    .await
}

/// Regression for #768: `mare model refresh` must soften/skip unreachable built-in optional keyless
/// local providers (like `ollama`/`lmstudio`) when not explicitly configured, exit 0 when
/// configured providers succeed (or none fail), and report explicit failures cleanly on stderr
/// without raw Lua tracebacks.
#[tokio::test]
async fn model_refresh_softens_optional_offline_local_providers_and_writes_explicit_errors_to_stderr() {
    let closed_port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };

    // 1. Offline optional local providers + reachable configured provider -> exit 0, no traceback.
    let env_ok = TestEnv::new().await;
    let mock = MockServer::start().await;
    mock.route("/models", vec![Resp::status(200, json!({ "data": [{ "id": "gpt-refreshed-768" }] }).to_string())]);
    std::fs::create_dir_all(env_ok.config_dir()).unwrap();
    std::fs::write(
        env_ok.config_dir().join("init.lua"),
        format!(
            "mare.setup {{ providers = {{ openai = {{ base_url = {:?}, api_key = \"sk-mock-768\" }} }} }}\n",
            mock.base
        ),
    )
    .unwrap();
    let out_ok = tokio::task::spawn_blocking(move || {
        mare_cmd()
            .args(["model", "refresh"])
            .current_dir(&env_ok.cwd)
            .env("MARE_HOME", env_ok.home.path())
            .stdin(std::process::Stdio::null())
            .run_output()
    })
    .await
    .unwrap();
    let stdout_ok = String::from_utf8_lossy(&out_ok.stdout).into_owned();
    let stderr_ok = String::from_utf8_lossy(&out_ok.stderr).into_owned();
    if std::net::TcpStream::connect(("127.0.0.1", 11434)).is_err()
        && std::net::TcpStream::connect(("127.0.0.1", 1234)).is_err()
    {
        assert_eq!(
            out_ok.status.code(),
            Some(0),
            "offline optional local providers must not fail model refresh:\nstdout={stdout_ok}\nstderr={stderr_ok}"
        );
    }
    assert!(
        stdout_ok.contains("openai: refreshed"),
        "configured openai provider should still refresh:\nstdout={stdout_ok}\nstderr={stderr_ok}"
    );
    assert!(
        !stdout_ok.contains("stack traceback") && !stderr_ok.contains("stack traceback"),
        "traceback leaked in model refresh:\nstdout={stdout_ok}\nstderr={stderr_ok}"
    );

    // 2. Explicitly configured local provider that is offline -> exits 1, clean error on stderr only.
    let env_fail = TestEnv::new().await;
    std::fs::create_dir_all(env_fail.config_dir()).unwrap();
    std::fs::write(
        env_fail.config_dir().join("init.lua"),
        format!(
            "mare.setup {{ providers = {{ custom_local = {{ wire = \"openai-chat\", base_url = \"http://127.0.0.1:{closed_port}/v1\", no_key = true }} }} }}\n"
        ),
    )
    .unwrap();
    let out_fail = mare_cmd()
        .args(["model", "refresh"])
        .current_dir(&env_fail.cwd)
        .env("MARE_HOME", env_fail.home.path())
        .stdin(std::process::Stdio::null())
        .run_output();
    let stdout_fail = String::from_utf8_lossy(&out_fail.stdout).into_owned();
    let stderr_fail = String::from_utf8_lossy(&out_fail.stderr).into_owned();
    assert_eq!(
        out_fail.status.code(),
        Some(1),
        "explicitly configured unreachable provider must fail with exit 1:\nstdout={stdout_fail}\nstderr={stderr_fail}"
    );
    assert!(
        stderr_fail.contains("custom_local"),
        "expected explicit provider failure on stderr:\nstdout={stdout_fail}\nstderr={stderr_fail}"
    );
    assert!(
        !stdout_fail.contains("custom_local:"),
        "explicit failure must not print on stdout:\nstdout={stdout_fail}\nstderr={stderr_fail}"
    );
    assert!(
        !stderr_fail.contains("stack traceback") && !stderr_fail.contains("runtime error:"),
        "raw Lua error details leaked to stderr:\nstderr={stderr_fail}"
    );
}

/// Issue #916: `how_to_login` suggests `/login <name>` when `mare.mode == "rpc"` and UI is
/// connected (`mare.ui.connected()`), and `mare login <name>` when no UI is connected.
#[tokio::test]
async fn rpc_connected_ui_suggests_slash_login_in_status_lines() {
    local(async {
        let env = TestEnv::new().await;
        let mut builder = env.host().faux(json!([{ "text": "ok" }])).no_session();
        builder.opts.mode = mare_plugin::Mode::Rpc;
        let h = builder.build().await;
        expose(&h);
        global(&h, "LLM", h.service_table("llm").unwrap());
        let (disconnected, connected): (String, String) = eval(
            &h,
            r#"
            local function collect()
                local out = {}
                for _, l in ipairs(LLM:status_lines()) do
                    out[#out + 1] = l.text
                end
                return table.concat(out, "\n")
            end
            local orig_connected = mare.ui and mare.ui.connected
            mare.ui = mare.ui or {}
            mare.ui.connected = function() return false end
            local off = collect()
            mare.ui.connected = function() return true end
            local on = collect()
            if orig_connected then mare.ui.connected = orig_connected end
            return off, on
            "#,
        )
        .await;
        assert!(
            disconnected.contains("`printenv GEMINI_API_KEY | mare login google --with-api-key`"),
            "disconnected rpc should suggest CLI: {disconnected}"
        );
        assert!(connected.contains("run /login google"), "connected rpc UI should suggest slash command: {connected}");
        h.shutdown().await;
    })
    .await
}

const CHAT_OK_SSE: &str = concat!(
    "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"}}]}\n\n",
    "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
    "data: [DONE]\n\n",
);

async fn gw_host(env: &TestEnv, server: &MockServer, extra_oauth: Value, extra_cfg: Value) -> Arc<Host> {
    let base = &server.base;
    let mut oauth = json!({
        "device_url": format!("{base}/oauth/device"),
        "token_url": format!("{base}/oauth/token"),
        "revoke_url": format!("{base}/oauth/revoke"),
        "client_id": "test-client",
        "scope": "openid offline_access",
        "params": { "audience": "gw" },
        "label": "Gateway plan",
    });
    if let (Some(dst), Some(src)) = (oauth.as_object_mut(), extra_oauth.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let h = env
        .host()
        .config(json!({
            "providers": {
                "gw": {
                    "wire_api": "chat",
                    "base_url": format!("{base}/gw/v1"),
                    "api_key_env": "GW_API_KEY",
                    "default_model": "gw-1",
                    "models": [{ "model_id": "gw-1" }],
                    "oauth": oauth,
                },
            },
            "plugins": { "llm": { "retry_base_ms": 1 } },
        }))
        .config(extra_cfg)
        .no_session()
        .build()
        .await;
    expose(&h);
    global(&h, "LLM", h.service_table("llm").unwrap());
    h
}

/// Generic data-tier RFC 8628 device login: form fields, sanitized prompt with anti-phishing
/// warning, pending -> approved, auth.json mode 0600 keeping other entries, Bearer header +
/// subscription marking on chat requests, auth_mode, and logout RFC 7009 revoke.
/// Ports pi `test/kimi-coding-oauth.test.ts:52` and Kimi `test/oauth.test.ts:331`.
#[tokio::test]
async fn data_oauth_device_login_polls_stores_and_uses_bearer_then_logout_revokes() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/oauth/device",
            vec![Resp::status(
                200,
                json!({
                    "device_code": "dev-secret-1",
                    "user_code": "\x1b[31mABCD-EFGH\x1b[0m",
                    "verification_uri": format!("{}/verify", server.base),
                    "verification_uri_complete": format!("{}/verify?user_code=ABCD-EFGH", server.base),
                    "expires_in": 600,
                    "interval": 1,
                })
                .to_string(),
            )],
        );
        server.route(
            "/oauth/token",
            vec![
                Resp::status(400, r#"{"error":"authorization_pending"}"#),
                Resp::status(
                    200,
                    r#"{"access_token":"gw-tok-secret-1","refresh_token":"gw-ref-secret-1","expires_in":3600}"#,
                ),
            ],
        );
        server.route("/gw/v1/chat/completions", vec![Resp::sse(CHAT_OK_SSE)]);
        server.route("/oauth/revoke", vec![Resp::status(200, "{}")]);

        let h = gw_host(&env, &server, json!({}), json!({ "model": "gw/gw-1" })).await;
        exec(
            &h,
            r#"mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1,
                 other = { type = "api_key", key = "sk-other-keep-0000" },
               }), { mode = 384 })"#,
        )
        .await;

        let (said, mode, status, sub_flag, auth_json, file_mode): (String, String, String, bool, String, i64) = eval(
            &h,
            r#"local said = {}
               local sub = false
               C.cordis:on("llm/usage", function(ev)
                 if ev.provider_id == "gw" and ev.subscription == true then sub = true end
               end)
               LLM:login("gw", { method = "device", say = function(t) said[#said + 1] = t end, ask = function() end })
               local p = LLM:provider("gw")
               local mode = p.auth_mode and p.auth_mode() or ""
               local lines = {}
               for _, l in ipairs(LLM:status_lines()) do
                 if l.provider == "gw" then lines[#lines + 1] = l.text end
               end
               local m = LLM:resolve("gw/gw-1")
               LLM:stream({ model = m, messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)
               local st = mare.fs.stat(mare.paths.auth)
               return table.concat(said, "\n"), mode, table.concat(lines, "\n"), sub, mare.fs.read(mare.paths.auth), st.mode or 0"#,
        )
        .await;

        assert!(said.contains("Gateway plan"), "{said}");
        assert!(said.contains("ABCD-EFGH") && !said.contains('\x1b'), "control chars stripped: {said}");
        assert!(said.contains("expires in 10 minutes"), "expiry from expires_in: {said}");
        assert!(said.contains("If a website or another person gave you this code, cancel."), "{said}");
        assert_eq!(mode, "oauth");
        assert!(status.contains("gw: Gateway plan"), "{status}");
        assert!(
            !status.contains("gw-tok-secret-1") && !status.contains("gw-ref-secret-1"),
            "tokens never appear in status: {status}"
        );
        assert!(sub_flag, "OAuth request must emit subscription = true");
        if cfg!(unix) {
            assert_eq!(file_mode & 0o777, 0o600, "auth.json must keep mode 0600");
        }
        assert!(auth_json.contains("sk-other-keep-0000"), "other entries preserved: {auth_json}");

        let dev_req = server.requests().into_iter().find(|r| r.path == "/oauth/device").unwrap();
        assert!(dev_req.body.contains("client_id=test-client"), "{}", dev_req.body);
        assert!(
            dev_req.body.contains("scope=openid+offline_access")
                || dev_req.body.contains("scope=openid%20offline_access"),
            "{}",
            dev_req.body
        );
        assert!(dev_req.body.contains("audience=gw"), "{}", dev_req.body);

        let chat_req = server.requests().into_iter().find(|r| r.path == "/gw/v1/chat/completions").unwrap();
        assert_eq!(chat_req.header("authorization"), Some("Bearer gw-tok-secret-1"));

        let (removed, left): (String, String) = eval(
            &h,
            r#"LLM:auth_set("gw", { type = "api_key", key = "sk-gw-stored-000" })
               local r = LLM:logout("gw")
               table.sort(r.removed)
               local t = mare.json.decode(mare.fs.read(mare.paths.auth))
               local keys = {}
               for k in pairs(t) do keys[#keys + 1] = k end
               table.sort(keys)
               return table.concat(r.removed, ","), table.concat(keys, ",")"#,
        )
        .await;
        assert_eq!(removed, "gw,gw-oauth");
        assert_eq!(left, "other,version");

        let rev_req = server.requests().into_iter().find(|r| r.path == "/oauth/revoke").unwrap();
        assert!(rev_req.body.contains("token=gw-ref-secret-1"), "{}", rev_req.body);
        assert!(rev_req.body.contains("token_type_hint=refresh_token"), "{}", rev_req.body);
        assert!(rev_req.body.contains("client_id=test-client"), "{}", rev_req.body);
        h.shutdown().await;
    })
    .await
}

/// Polling waits `interval` before the first poll, honours a server-supplied `slow_down` interval,
/// adds 5 s on `slow_down` without one, and cancels immediately both while waiting and during an
/// in-flight token request.
/// Ports pi `test/oauth-device-code.test.ts:68,98,131` and mare `login.rs:907`.
#[tokio::test]
async fn data_oauth_poll_waits_interval_handles_slow_down_and_cancel() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        let hold_req = Arc::new(tokio::sync::Notify::new());
        server.route(
            "/oauth/device",
            vec![
                Resp::status(
                    200,
                    json!({
                        "device_code": "dc-1",
                        "user_code": "CODE-1",
                        "verification_uri": format!("{}/verify", server.base),
                        "expires_in": 60,
                        "interval": 1,
                    })
                    .to_string(),
                ),
                Resp::status(
                    200,
                    json!({
                        "device_code": "dc-2",
                        "user_code": "CODE-2",
                        "verification_uri": format!("{}/verify", server.base),
                        "expires_in": 60,
                        "interval": 30,
                    })
                    .to_string(),
                ),
                Resp::status(
                    200,
                    json!({
                        "device_code": "dc-3",
                        "user_code": "CODE-3",
                        "verification_uri": format!("{}/verify", server.base),
                        "expires_in": 60,
                        "interval": 1,
                    })
                    .to_string(),
                ),
            ],
        );
        server.route(
            "/oauth/token",
            vec![
                Resp::status(400, r#"{"error":"slow_down","interval":2}"#),
                Resp::status(400, r#"{"error":"slow_down"}"#),
                Resp::status(200, r#"{"access_token":"tok-slow","expires_in":3600}"#),
                Resp::status(200, r#"{"access_token":"tok-cancelled","expires_in":3600}"#).hold(hold_req.clone()),
            ],
        );
        let h = gw_host(&env, &server, json!({}), json!({})).await;
        let (elapsed_ms, logged_after_wait_cancel, logged_after_req_cancel, wait_ok, req_ok, has_auth): (
            i64,
            i64,
            i64,
            bool,
            bool,
            bool,
        ) = eval(
            &h,
            r#"local logged = 0
               C.cordis:on("llm/login", function() logged = logged + 1 end)
               local t0 = mare.task.clock()
               LLM:login("gw", { method = "device", say = function() end, ask = function() end })
               local elapsed = math.floor(mare.task.clock() - t0)
               LLM:auth_set("gw-oauth", nil)

               local c1 = mare.task.token()
               local say1 = false
               mare.task.spawn(function()
                 while not say1 do mare.task.sleep(20) end
                 c1:cancel()
               end)
               local ok1 = pcall(LLM.login, LLM, "gw", {
                 method = "device",
                 cancel = c1,
                 say = function() say1 = true end,
                 ask = function() end,
               })
               local l1 = logged

               local c2 = mare.task.token()
               local say2 = false
               mare.task.spawn(function()
                 while not say2 do mare.task.sleep(20) end
                 mare.task.sleep(1150)
                 c2:cancel()
               end)
               local ok2 = pcall(LLM.login, LLM, "gw", {
                 method = "device",
                 cancel = c2,
                 say = function() say2 = true end,
                 ask = function() end,
               })
               local l2 = logged
               return elapsed, l1, l2, ok1, ok2, LLM:auth_get("gw-oauth") ~= nil"#,
        )
        .await;
        hold_req.notify_waiters();

        // 1 s before first poll + 2 s server slow_down + (2 + 5) s default slow_down = ~10 s
        assert!(elapsed_ms >= 9000, "expected >= 9000 ms for 1+2+7 s polling schedule, got {elapsed_ms} ms");
        assert!(!wait_ok, "cancel during wait must fail");
        assert!(!req_ok, "cancel during in-flight request must fail");
        assert_eq!((logged_after_wait_cancel, logged_after_req_cancel), (1, 1), "cancelled login emits no llm/login");
        assert!(!has_auth, "cancelled login must not persist tokens");
        h.shutdown().await;
    })
    .await
}

/// Terminal outcomes (`expired_token`, `access_denied`, unknown error, non-JSON bodies) fail with
/// `llm.login_failed` and store nothing; missing `refresh_token`, missing/negative/huge
/// `expires_in` are handled safely.
/// Ports pi `test/kimi-coding-oauth.test.ts:121,143` and Kimi `test/oauth.test.ts:270-288`.
#[tokio::test]
async fn data_oauth_terminal_outcomes_non_json_and_expires_bounds() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        let dev = |code: &str| {
            Resp::status(
                200,
                json!({
                    "device_code": code,
                    "user_code": "U-1",
                    "verification_uri": format!("{}/verify", server.base),
                    "expires_in": 60,
                    "interval": 1,
                })
                .to_string(),
            )
        };
        server.route(
            "/oauth/device",
            vec![
                dev("d1"),
                dev("d2"),
                dev("d3"),
                Resp::status(200, "<html>raw-device-secret</html>"),
                dev("d4"),
                dev("d5"),
                dev("d6"),
                dev("d7"),
            ],
        );
        server.route(
            "/oauth/token",
            vec![
                Resp::status(400, r#"{"error":"expired_token"}"#),
                Resp::status(400, r#"{"error":"access_denied"}"#),
                Resp::status(400, r#"{"error":"invalid_client"}"#),
                Resp::status(200, "not-json-body-secret"),
                Resp::status(200, r#"{"access_token":"no-ref-tok"}"#),
                Resp::status(200, r#"{"access_token":"neg-exp-tok","expires_in":-50}"#),
                Resp::status(200, r#"{"access_token":"huge-exp-tok","expires_in":1e30}"#),
            ],
        );
        let h = gw_host(&env, &server, json!({}), json!({})).await;
        let out: String = eval(
            &h,
            r#"local results = {}
               local function attempt()
                 local ok, err = pcall(LLM.login, LLM, "gw", { method = "device", say = function() end, ask = function() end })
                 if ok then
                   local a = LLM:auth_get("gw-oauth")
                   local left = a.expires ~= nil and ("%.0f"):format((a.expires - mare.task.now()) / 1000) or "nil"
                   LLM:auth_set("gw-oauth", nil)
                   return ("ok:ref=%s:left=%s"):format(tostring(a.refresh), left)
                 end
                 return "err:" .. tostring(type(err) == "table" and (err.code .. ":" .. err.message) or err)
               end
               for i = 1, 8 do
                 results[i] = attempt()
               end
               return table.concat(results, "\n")"#,
        )
        .await;
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 8, "{out}");
        assert!(lines[0].contains("expired"), "{}", lines[0]);
        assert!(lines[1].contains("denied"), "{}", lines[1]);
        assert!(lines[2].contains("invalid_client"), "{}", lines[2]);
        assert!(lines[3].contains("non-JSON") && !lines[3].contains("raw-device-secret"), "{}", lines[3]);
        assert!(lines[4].contains("non-JSON") && !lines[4].contains("not-json-body-secret"), "{}", lines[4]);
        // missing expires_in -> nil (no invented date), missing refresh_token -> nil
        assert_eq!(lines[5], "ok:ref=nil:left=nil", "{}", lines[5]);
        // negative expires_in -> nil (no invented date)
        assert_eq!(lines[6], "ok:ref=nil:left=nil", "{}", lines[6]);
        // huge expires_in -> clamped to <= 1 year
        let left7: f64 = lines[7].split("left=").nth(1).unwrap().parse().unwrap();
        assert!(left7 <= 366.0 * 86400.0 && left7 > 300.0 * 86400.0, "huge expires_in clamped: {}", lines[7]);
        h.shutdown().await;
    })
    .await
}

/// Non-https (non-loopback) verification URLs and URLs with control characters are refused before
/// anything is shown; invalid oauth config fields name the offending field; `oauth = false` turns
/// OAuth off in an overlay.
/// Ports pi `test/xai-oauth.test.ts:211` and Codex `gateway_oauth_tests.rs:86`.
#[tokio::test]
async fn data_oauth_refuses_non_https_urls_bad_fields_and_overlay_disable() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/oauth/device",
            vec![
                Resp::status(
                    200,
                    r#"{"device_code":"d1","user_code":"U-1","verification_uri":"http://evil.example/device","expires_in":60}"#,
                ),
                Resp::status(
                    200,
                    format!(
                        r#"{{"device_code":"d2","user_code":"U-2","verification_uri":"{}/verify\u0007","expires_in":60}}"#,
                        server.base
                    ),
                ),
                Resp::status(
                    200,
                    r#"{"device_code":"d3","user_code":"U-3","verification_uri":"https://good.example/\u202Emoc.live","expires_in":60}"#,
                ),
                Resp::status(
                    200,
                    r#"{"device_code":"d4","user_code":"U-4","verification_uri":"https://good.example/\u009B31m","expires_in":60}"#,
                ),
            ],
        );
        let h = gw_host(&env, &server, json!({}), json!({})).await;
        let (ok1, err1, said1, ok2, err2, said2, ok3, err3, said3, ok4, err4, said4): (
            bool,
            String,
            i64,
            bool,
            String,
            i64,
            bool,
            String,
            i64,
            bool,
            String,
            i64,
        ) = eval(
            &h,
            r#"local function run()
                 local n = 0
                 local ok, e = pcall(LLM.login, LLM, "gw", { method = "device", say = function() n = n + 1 end, ask = function() end })
                 return ok, tostring(type(e) == "table" and e.message or e), n
               end
               local ok1, e1, n1 = run()
               local ok2, e2, n2 = run()
               local ok3, e3, n3 = run()
               local ok4, e4, n4 = run()
               return ok1, e1, n1, ok2, e2, n2, ok3, e3, n3, ok4, e4, n4"#,
        )
        .await;
        assert!(!ok1 && err1.contains("https"), "{err1}");
        assert_eq!(said1, 0, "must refuse non-https URI before showing anything");
        assert!(!ok2 && err2.contains("printable ASCII"), "{err2}");
        assert_eq!(said2, 0, "must refuse control chars in URI before showing anything");
        assert!(!ok3 && err3.contains("printable ASCII"), "{err3}");
        assert_eq!(said3, 0, "must refuse bidi override U+202E in URI before showing anything");
        assert!(!ok4 && err4.contains("printable ASCII"), "{err4}");
        assert_eq!(said4, 0, "must refuse C1 U+009B in URI before showing anything");
        h.shutdown().await;

        let bad_cases = [
            (
                json!({
                    "device_url": "http://remote.example.com/device",
                    "token_url": "https://auth.example.com/token",
                    "client_id": "c",
                }),
                "oauth.device_url",
                "must be an https:// URL",
            ),
            (
                json!({
                    "device_url": "https://auth.example.com/device",
                    "token_url": "http://remote.example.com/token",
                    "client_id": "c",
                }),
                "oauth.token_url",
                "must be an https:// URL",
            ),
            (
                json!({
                    "device_url": "https://auth.example.com/device",
                    "token_url": "https://auth.example.com/token",
                    "revoke_url": "http://remote.example.com/revoke",
                    "client_id": "c",
                }),
                "oauth.revoke_url",
                "must be an https:// URL",
            ),
            (
                json!({
                    "device_url": "https://auth.example.com/\u{202E}device",
                    "token_url": "https://auth.example.com/token",
                    "client_id": "c",
                }),
                "oauth.device_url",
                "printable ASCII",
            ),
            (
                json!({
                    "device_url": "https://auth.example.com/device",
                    "client_id": "c",
                }),
                "oauth.token_url",
                "is required",
            ),
            (
                json!({
                    "device_url": "https://auth.example.com/device",
                    "token_url": "https://auth.example.com/token",
                    "client_id": "c",
                    "bogus": true,
                }),
                "oauth.bogus",
                "unknown field",
            ),
        ];
        for (oauth_cfg, expected_field, expected_detail) in bad_cases {
            let h = env
                .host()
                .config(json!({
                    "providers": {
                        "badgw": {
                            "wire_api": "chat",
                            "base_url": "https://gw.example.com/v1",
                            "oauth": oauth_cfg,
                        }
                    }
                }))
                .no_session()
                .build()
                .await;
            expose(&h);
            let diag: String = eval(
                &h,
                r#"local out = {}
                   for _, l in ipairs(C.cordis:get("llm"):status_lines()) do
                     if l.provider == "badgw" then out[#out + 1] = l.text end
                   end
                   return table.concat(out, "\n")"#,
            )
            .await;
            assert!(diag.contains(expected_field), "expected {expected_field} in: {diag}");
            assert!(diag.contains(expected_detail), "expected {expected_detail} in: {diag}");
            assert!(!diag.contains("(?i)") && !diag.contains("$:"), "unreadable validator text in: {diag}");
            assert!(!diag.contains('\u{202E}'), "bidi control char leaked in: {diag}");
            h.shutdown().await;
        }

        // Overlay `oauth = false` disables OAuth cleanly.
        let h_off = env
            .host()
            .config(json!({
                "providers": {
                    "gw": {
                        "wire_api": "chat",
                        "base_url": format!("{}/gw/v1", server.base),
                        "oauth": false,
                    }
                }
            }))
            .no_session()
            .build()
            .await;
        global(&h_off, "LLM", h_off.service_table("llm").unwrap());
        let (has_oauth_key, methods): (bool, String) = eval(
            &h_off,
            r#"local p = LLM:provider("gw")
               return p.oauth_key ~= nil, table.concat(p.login.methods, ",")"#,
        )
        .await;
        assert!(!has_oauth_key);
        assert_eq!(methods, "api_key");
        h_off.shutdown().await;
    })
    .await
}

/// Refresh keeps an unrotated refresh token, rotates when given a new one, retries 429 in
/// `prepare`, refuses on `invalid_grant` without silently falling back to an API key env var, and
/// refuses expired records without a refresh token.
/// Ports pi `test/kimi-coding-oauth.test.ts:194,231` and Kimi `test/oauth.test.ts:368,408`.
#[tokio::test]
async fn data_oauth_refresh_rotation_errors_and_no_api_key_fallback() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("GW_API_KEY", "sk-env-must-not-be-used");
        let server = MockServer::start().await;
        server.route(
            "/oauth/token",
            vec![
                // 1. unrotated refresh (no refresh_token in response)
                Resp::status(200, r#"{"access_token":"acc-unrot","expires_in":3600}"#),
                // 2. rotated refresh
                Resp::status(200, r#"{"access_token":"acc-rot","refresh_token":"r-new","expires_in":3600}"#),
                // 3. 429 then success in prepare
                Resp::status(429, r#"{"error":"slow_down"}"#),
                Resp::status(200, r#"{"access_token":"acc-after-429","refresh_token":"r-429","expires_in":3600}"#),
                // 4. invalid_grant -> must refuse prompt and NOT fall back to GW_API_KEY
                Resp::status(400, r#"{"error":"invalid_grant"}"#),
            ],
        );
        server.route(
            "/gw/v1/chat/completions",
            vec![
                Resp::sse(CHAT_OK_SSE),
                Resp::sse(CHAT_OK_SSE),
                Resp::sse(CHAT_OK_SSE),
                Resp::sse(CHAT_OK_SSE),
                Resp::status(401, r#"{"error":{"message":"revoked"}}"#),
            ],
        );
        let h = gw_host(&env, &server, json!({}), json!({ "model": "gw/gw-1" })).await;

        let (r1_acc, r1_ref, r2_acc, r2_ref): (String, String, String, String) = eval(
            &h,
            r#"LLM:auth_set("gw-oauth", { type = "oauth", access = "old-1", refresh = "r-keep", expires = 0 })
               local m = LLM:resolve("gw/gw-1")
               LLM:stream({ model = m, messages = { { role = "user", content = { { type = "text", text = "1" } } } } }, function() end)
               local a1 = LLM:auth_get("gw-oauth")
               LLM:auth_set("gw-oauth", { type = "oauth", access = "old-2", refresh = "r-keep", expires = 0 })
               LLM:stream({ model = m, messages = { { role = "user", content = { { type = "text", text = "2" } } } } }, function() end)
               local a2 = LLM:auth_get("gw-oauth")
               return a1.access, a1.refresh, a2.access, a2.refresh"#,
        )
        .await;
        assert_eq!((r1_acc.as_str(), r1_ref.as_str()), ("acc-unrot", "r-keep"));
        assert_eq!((r2_acc.as_str(), r2_ref.as_str()), ("acc-rot", "r-new"));

        // 429 retried by prepare -> prompt succeeds
        exec(
            &h,
            r#"LLM:auth_set("gw-oauth", { type = "oauth", access = "old-3", refresh = "r-3", expires = 0 })"#,
        )
        .await;
        let prompt_ok = h.prompt("hello", json!({})).await.unwrap();
        assert!(prompt_ok["not_sent"].is_null(), "429 should retry and succeed: {prompt_ok}");

        // invalid_grant -> refuses prompt and NEVER falls back to GW_API_KEY
        let chat_before = server.count("/gw/v1/chat/completions");
        exec(
            &h,
            r#"LLM:auth_set("gw-oauth", { type = "oauth", access = "old-4", refresh = "r-bad", expires = 0 })"#,
        )
        .await;
        let prompt_fail = h.prompt("hello", json!({})).await.unwrap();
        assert_eq!(prompt_fail["not_sent"], true, "{prompt_fail}");
        let msg = prompt_fail["error"]["message"].as_str().unwrap();
        assert!(msg.contains("mare login gw"), "error must name login command: {msg}");
        assert!(!msg.contains("r-bad") && !msg.contains("sk-env-must-not-be-used"), "no secret leak: {msg}");
        assert_eq!(
            server.count("/gw/v1/chat/completions"),
            chat_before,
            "must never silently fall back to API key"
        );

        // Past `expires` with no refresh_token: still send it; if server accepts, prompt succeeds;
        // if server replies 401, fail naming the sign-in command without hitting /token.
        let token_before_noref = server.count("/oauth/token");
        exec(&h, r#"LLM:auth_set("gw-oauth", { type = "oauth", access = "only-acc", expires = 0 })"#).await;
        let prompt_noref_ok = h.prompt("hello", json!({})).await.unwrap();
        assert!(prompt_noref_ok["not_sent"].is_null(), "no-refresh token must be sent: {prompt_noref_ok}");
        let (stop_nr, kind_nr, err_nr): (String, String, String) = eval(
            &h,
            r#"local m = LLM:resolve("gw/gw-1")
               local r = LLM:stream({ model = m, messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)
               return tostring(r.stop_reason), tostring(r.error_kind), tostring(r.error)"#,
        )
        .await;
        assert_eq!(stop_nr, "error");
        assert_eq!(kind_nr, "auth");
        assert!(err_nr.contains("mare login gw") || err_nr.contains("/login gw"), "{err_nr}");
        assert_eq!(server.count("/oauth/token"), token_before_noref, "no refresh attempt without refresh_token");
        let status_noref: String = eval(
            &h,
            r#"LLM:auth_set("gw-oauth", { type = "oauth", access = "only-acc" })
               local out = {}
               for _, l in ipairs(LLM:status_lines()) do
                 if l.provider == "gw" then out[#out + 1] = l.text end
               end
               return table.concat(out, "\n")"#,
        )
        .await;
        assert!(!status_noref.contains("expires"), "must not invent expiry in status: {status_noref}");
        h.shutdown().await;
    })
    .await
}

/// Short token lifetimes (<= 5 min) refresh early by half the lifetime instead of 5 minutes, so a
/// 5-minute token does not refresh before every request; older records keep the 5-minute window.
#[tokio::test]
async fn data_oauth_short_lifetime_refreshes_at_half_life_not_every_request() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/oauth/device",
            vec![Resp::status(
                200,
                json!({
                    "device_code": "dc-short",
                    "user_code": "SHRT-1",
                    "verification_uri": format!("{}/verify", server.base),
                    "expires_in": 60,
                    "interval": 1,
                })
                .to_string(),
            )],
        );
        server.route(
            "/oauth/token",
            vec![
                Resp::status(200, r#"{"access_token":"acc-short-1","refresh_token":"r-s1","expires_in":300}"#),
                Resp::status(200, r#"{"access_token":"acc-short-2","refresh_token":"r-s2","expires_in":300}"#),
            ],
        );
        server.route(
            "/gw/v1/chat/completions",
            vec![Resp::sse(CHAT_OK_SSE), Resp::sse(CHAT_OK_SSE), Resp::sse(CHAT_OK_SSE)],
        );
        let h = gw_host(&env, &server, json!({}), json!({ "model": "gw/gw-1" })).await;
        let (life_ms, refreshed_access): (i64, String) = eval(
            &h,
            r#"LLM:login("gw", { method = "device", say = function() end, ask = function() end })
               local a = LLM:auth_get("gw-oauth")
               local m = LLM:resolve("gw/gw-1")
               LLM:stream({ model = m, messages = { { role = "user", content = { { type = "text", text = "1" } } } } }, function() end)
               LLM:stream({ model = m, messages = { { role = "user", content = { { type = "text", text = "2" } } } } }, function() end)
               -- Now move inside half-life (100s left of 300s lifetime, < 150s skew) -> refreshes once.
               LLM:auth_set("gw-oauth", {
                 type = "oauth",
                 access = a.access,
                 refresh = a.refresh,
                 expires = mare.task.now() + 100000,
                 expires_in_ms = a.expires_in_ms,
               })
               LLM:stream({ model = m, messages = { { role = "user", content = { { type = "text", text = "3" } } } } }, function() end)
               return a.expires_in_ms, LLM:auth_get("gw-oauth").access"#,
        )
        .await;
        assert_eq!(life_ms, 300_000);
        assert_eq!(server.count("/oauth/token"), 2, "1 login + 1 refresh (not before first two prompts)");
        assert_eq!(refreshed_access, "acc-short-2");
        h.shutdown().await;
    })
    .await
}

/// Polling retries a dropped connection, HTTP 503, and HTTP 429 (`Retry-After`) until the deadline,
/// and includes the last error when the deadline expires.
#[tokio::test]
async fn data_oauth_poll_retries_transient_errors_and_reports_last_error_on_timeout() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn read_http_req(sock: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&buf[..pos]);
                let len = headers
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                if buf.len() >= pos + 4 + len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    async fn write_http_resp(sock: &mut tokio::net::TcpStream, status: &str, headers: &str, body: &str) {
        let raw = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(raw.as_bytes()).await;
    }

    local(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let base_srv = base.clone();
        let server_task = tokio::spawn(async move {
            let mut dev_n = 0;
            let mut tok_n = 0;
            for _ in 0..12 {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let req = read_http_req(&mut sock).await;
                if req.starts_with("POST /oauth/device ") {
                    dev_n += 1;
                    let expires = if dev_n == 1 { 30 } else { 2 };
                    let body = json!({
                        "device_code": format!("dc-{dev_n}"),
                        "user_code": "RTRY-1",
                        "verification_uri": format!("{base_srv}/verify"),
                        "expires_in": expires,
                        "interval": 1,
                    })
                    .to_string();
                    write_http_resp(&mut sock, "200 OK", "", &body).await;
                } else if req.starts_with("POST /oauth/token ") {
                    tok_n += 1;
                    match tok_n {
                        1 => write_http_resp(&mut sock, "503 Service Unavailable", "", "{}").await,
                        2 => {
                            // Drop connection with no HTTP response.
                            drop(sock);
                        }
                        3 => {
                            write_http_resp(&mut sock, "429 Too Many Requests", "Retry-After: 1\r\n", "{}").await;
                        }
                        4 => {
                            write_http_resp(&mut sock, "200 OK", "", r#"{"access_token":"tok-after-flaps","expires_in":3600}"#).await;
                        }
                        _ => {
                            write_http_resp(&mut sock, "503 Service Unavailable", "", "{}").await;
                        }
                    }
                }
            }
        });

        let env = TestEnv::new().await;
        let h = env
            .host()
            .config(json!({
                "providers": {
                    "gw": {
                        "wire_api": "chat",
                        "base_url": format!("{base}/gw/v1"),
                        "default_model": "gw-1",
                        "models": [{ "model_id": "gw-1" }],
                        "oauth": {
                            "device_url": format!("{base}/oauth/device"),
                            "token_url": format!("{base}/oauth/token"),
                            "client_id": "test-client",
                            "label": "Gateway plan",
                        },
                    },
                },
            }))
            .no_session()
            .build()
            .await;
        global(&h, "LLM", h.service_table("llm").unwrap());

        let (tok, ok2, err2): (String, bool, String) = eval(
            &h,
            r#"LLM:login("gw", { method = "device", say = function() end, ask = function() end })
               local tok = LLM:auth_get("gw-oauth").access
               local ok2, e2 = pcall(LLM.login, LLM, "gw", { method = "device", say = function() end, ask = function() end })
               return tok, ok2, tostring(type(e2) == "table" and e2.message or e2)"#,
        )
        .await;
        assert_eq!(tok, "tok-after-flaps");
        assert!(!ok2 && err2.contains("timed out") && err2.contains("503"), "timeout must report last error: {err2}");
        server_task.abort();
        h.shutdown().await;
    })
    .await
}

/// On 401: re-reads auth.json first (uses a concurrently rotated token without calling /token),
/// then if unchanged forces one refresh and retries once. A second 401 fails naming the command
/// to sign in again, with no token leak.
/// Ports pattern `providers/auth.rs:181`.
#[tokio::test]
async fn data_oauth_401_rereads_forces_refresh_retries_once_and_second_401_names_login() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/oauth/token",
            vec![
                Resp::status(200, r#"{"access_token":"acc-refreshed","refresh_token":"r-2","expires_in":3600}"#),
                Resp::status(200, r#"{"access_token":"acc-still-bad","refresh_token":"r-3","expires_in":3600}"#),
            ],
        );
        server.route(
            "/gw/v1/chat/completions",
            vec![
                // Scenario 1: 401 -> disk already rotated -> retry succeeds with rotated token
                Resp::status(401, r#"{"error":{"message":"expired"}}"#),
                Resp::sse(CHAT_OK_SSE),
                // Scenario 2: 401 -> disk unchanged -> forced refresh -> retry succeeds
                Resp::status(401, r#"{"error":{"message":"expired"}}"#),
                Resp::sse(CHAT_OK_SSE),
                // Scenario 3: 401 -> forced refresh -> second 401 -> error names login command
                Resp::status(401, r#"{"error":{"message":"unauthorized"}}"#),
                Resp::status(401, r#"{"error":{"message":"unauthorized"}}"#),
            ],
        );
        let h = gw_host(&env, &server, json!({}), json!({ "model": "gw/gw-1" })).await;

        let (ok1, ok2, stop3, kind3, err3): (bool, bool, String, String, String) = eval(
            &h,
            r#"local m = LLM:resolve("gw/gw-1")
               local function ask()
                 return LLM:stream({ model = m, messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)
               end
               local future = mare.task.now() + 3600000
               LLM:auth_set("gw-oauth", { type = "oauth", access = "acc-old", refresh = "r-1", expires = future })
               local rotated = false
               C.cordis:on("provider/request", function(w, next)
                 if not rotated then
                   rotated = true
                   LLM:auth_set("gw-oauth", { type = "oauth", access = "acc-rotated", refresh = "r-9", expires = future })
                 end
                 return next()
               end)
               local r1 = ask()
               local r2 = ask()
               local r3 = ask()
               return r1.stop_reason ~= "error", r2.stop_reason ~= "error", tostring(r3.stop_reason), tostring(r3.error_kind), tostring(r3.error)"#,
        )
        .await;
        assert!(ok1 && ok2, "first two scenarios succeed");
        assert_eq!(stop3, "error", "second 401 must fail");
        assert_eq!(kind3, "auth", "second 401 must be kind=auth: {err3}");
        assert!(
            err3.contains("mare login gw") || err3.contains("/login gw"),
            "second 401 must name sign-in command: {err3}"
        );
        assert!(!err3.contains("acc-still-bad") && !err3.contains("r-3"), "no token leak: {err3}");
        let auths: Vec<String> = server
            .requests()
            .into_iter()
            .filter(|r| r.path == "/gw/v1/chat/completions")
            .filter_map(|r| r.header("authorization").map(str::to_owned))
            .collect();
        assert_eq!(
            auths,
            vec![
                "Bearer acc-old",
                "Bearer acc-rotated",
                "Bearer acc-rotated",
                "Bearer acc-refreshed",
                "Bearer acc-refreshed",
                "Bearer acc-still-bad",
            ]
        );
        assert_eq!(server.count("/oauth/token"), 2);
        h.shutdown().await;
    })
    .await
}

/// Priority stays init.lua `api_key` > auth.json OAuth > auth.json stored key > env, catalog
/// scopes differ between API key and OAuth so caches never mix, and CLI/RPC login work cleanly.
#[tokio::test]
async fn data_oauth_priority_catalog_scope_isolation_and_rpc_login() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("GW_API_KEY", "sk-env-secret-9999");
        let server = MockServer::start().await;
        server.route(
            "/oauth/device",
            vec![Resp::status(
                200,
                json!({
                    "device_code": "dc-rpc",
                    "user_code": "RPC-1234",
                    "verification_uri": format!("{}/verify", server.base),
                    "expires_in": 60,
                    "interval": 1,
                })
                .to_string(),
            )],
        );
        server.route(
            "/oauth/token",
            vec![Resp::status(200, r#"{"access_token":"acc-rpc-tok","refresh_token":"ref-rpc","expires_in":3600}"#)],
        );
        server.route(
            "/gw/v1/models",
            vec![
                Resp::status(200, r#"{"data":[{"id":"key-only-model"}]}"#),
                Resp::status(200, r#"{"data":[{"id":"oauth-only-model"}]}"#),
            ],
        );

        let mut builder = env
            .host()
            .config(json!({
                "providers": {
                    "gw": {
                        "wire_api": "chat",
                        "base_url": format!("{}/gw/v1", server.base),
                        "api_key_env": "GW_API_KEY",
                        "default_model": "gw-1",
                        "models": [{ "model_id": "gw-1" }],
                        "oauth": {
                            "device_url": format!("{}/oauth/device", server.base),
                            "token_url": format!("{}/oauth/token", server.base),
                            "client_id": "test-client",
                            "label": "Gateway plan",
                        },
                    },
                },
            }))
            .no_session();
        builder.opts.mode = mare_plugin::Mode::Rpc;
        let h = builder.build().await;
        expose(&h);
        global(&h, "LLM", h.service_table("llm").unwrap());

        let (key_models, oauth_models, notified, method_oauth, method_key): (String, String, String, String, String) =
            eval(
                &h,
                r#"local notified = {}
                   mare.ui.connected = function() return true end
                   mare.ui.notify = function(msg) notified[#notified + 1] = tostring(msg) end
                   mare.ui.print = function() end
                   -- 1. API key via env -> fetches key-only-model
                   LLM:refresh_catalog({ name = "gw", force = true })
                   local function list_ids()
                     local ids = {}
                     for _, m in ipairs(LLM:models("gw")) do ids[#ids + 1] = m.id end
                     table.sort(ids)
                     return table.concat(ids, ",")
                   end
                   local m1 = list_ids()
                   -- 2. RPC device login -> notifies code, stores gw-oauth, switches catalog scope
                   LLM:login("gw", { method = "device" })
                   local s_oauth = LLM:auth_status("gw").providers[1].method
                   LLM:refresh_catalog({ name = "gw", force = true })
                   local m2 = list_ids()
                   -- 3. Stored API key added alongside OAuth -> OAuth still wins
                   LLM:login("gw", { method = "api_key", key = "sk-stored-gw-0000" })
                   local s_still_oauth = LLM:auth_status("gw").providers[1].method
                   assert(s_still_oauth == "Gateway plan", "OAuth must beat stored API key: " .. tostring(s_still_oauth))
                   -- 4. Logout removes both -> falls back to env API key
                   LLM:logout("gw")
                   local s_key = LLM:auth_status("gw").providers[1].method
                   return m1, m2, table.concat(notified, "\n"), s_oauth, s_key"#,
            )
            .await;

        assert!(key_models.contains("key-only-model") && !key_models.contains("oauth-only-model"), "{key_models}");
        assert!(
            oauth_models.contains("oauth-only-model") && !oauth_models.contains("key-only-model"),
            "{oauth_models}"
        );
        assert!(notified.contains("RPC-1234") && !notified.contains("acc-rpc-tok"), "{notified}");
        assert_eq!(method_oauth, "Gateway plan");
        assert_eq!(method_key, "API key");
        h.shutdown().await;

        // Explicit init.lua api_key beats stored OAuth login and status_lines warns.
        let h_cfg = gw_host(&env, &server, json!({}), json!({ "providers": { "gw": { "api_key": "GW_API_KEY" } } })).await;
        let (mode, status): (String, String) = eval(
            &h_cfg,
            r#"LLM:auth_set("gw-oauth", { type = "oauth", access = "acc-shadowed", refresh = "ref-s", expires = mare.task.now() + 3600000 })
               local p = LLM:provider("gw")
               local out = {}
               for _, l in ipairs(LLM:status_lines()) do
                 if l.provider == "gw" then out[#out + 1] = (l.warning and "W " or "") .. l.text end
               end
               return p.auth_mode(), table.concat(out, "\n")"#,
        )
        .await;
        assert_eq!(mode, "api_key", "explicit init.lua api_key wins over OAuth");
        assert!(status.contains("W ") && status.contains("gw-oauth"), "status warns about override: {status}");
        assert!(!status.contains("sk-env-secret-9999") && !status.contains("acc-shadowed"), "{status}");
        h_cfg.shutdown().await;
    })
    .await
}
