//! SPEC §3.3.2: login and provider management — logout removes every credential of a provider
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
        .config(json!({ "plugins": {
            "provider-openai": {
                "base_url": format!("{base}/openai"),
                "codex_base_url": format!("{base}/codex"),
                "auth_base_url": format!("{base}/auth"),
                "transport": "http",
            },
            "provider-anthropic": { "base_url": format!("{base}/anthropic") },
            "provider-openai-compat": { "endpoints": { "deepseek": { "base_url": format!("{base}/compat") } } },
            "provider-google": { "base_url": format!("{base}/google") },
            "llm": { "retry_base_ms": 1 },
        } }))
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

/// L1: `/logout openai` also removes the ChatGPT login stored under `openai-codex`, revoking its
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

/// A revoke that fails doesn't keep the login (best effort, Codex revoke.rs).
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

/// Device-code login (Codex device_code_auth.rs): user code, a pending poll, then the code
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
        assert!(lines.contains("google: not logged in — run `mare login google` or set GEMINI_API_KEY"), "{lines}");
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
            r#"local m = LLM:resolve("deepseek/deepseek-chat")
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
               return err("google/gemini-2.5-pro"), err("anthropic/claude-sonnet-5-5")"#,
        )
        .await;
        assert!(g.contains("`mare login google` or set GEMINI_API_KEY"), "{g}");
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
        let h = host(&env, &server, json!({ "model_aliases": { "fast": "deepseek/deepseek-chat" } })).await;
        let fast: String = eval(&h, r#"return LLM:resolve("fast").ref"#).await;
        assert_eq!(fast, "deepseek/deepseek-chat");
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
        server.route("/compat", vec![Resp::sse(fixture("openai-compat.sse"))]);
        let h = host(&env, &server, json!({ "fallback_models": ["fast", "deepseek/deepseek-chat"], "model_aliases": { "fast": "deepseek/deepseek-chat" } })).await;
        let (provider, from, events): (String, String, i64) = eval(
            &h,
            r#"local r = LLM:stream({ model = LLM:resolve("anthropic/claude-sonnet-5-5"), messages = { { role = "user", content = { { type = "text", text = "hi" } } } } })
               return r.provider, tostring(r.fallback_from), #(r.content or {})"#,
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

/// SPEC §3.6 part six: a ChatGPT token about to expire is refreshed before the prompt's first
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
        let error = prompt["error"].as_str().unwrap();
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
        (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let (code, out) = run(&["login", "anthropic", "--with-api-key"], Some("sk-ant-cli-0123456789\n"));
    assert_eq!(code, 0, "{out}");
    let auth = std::fs::read_to_string(env.config_dir().join("auth.json")).unwrap();
    assert!(auth.contains("sk-ant-cli-0123456789"));
    let (code, out) = run(&["login", "status"], None);
    assert_eq!(code, 0);
    assert!(out.contains("anthropic: API key (sk-…6789, auth.json)"), "{out}");
    let (code, out) = run(&["login", "anthropic"], None);
    assert_eq!(code, 2, "an API key never comes from a visible prompt: {out}");
    let (code, out) = run(&["logout"], None);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("logged out of anthropic"), "{out}");
    assert!(!std::fs::read_to_string(env.config_dir().join("auth.json")).unwrap().contains("sk-ant"));
    assert_registered(env.home.path());
}

/// Non-openai providers declaring `oauth_key` receive `method = "auto"` on `mare login <provider>`
/// without a core provider-name special case (SPEC §3.3.2).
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
        (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let (code, out) = run(&["login", "acme"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("acme-method=auto"), "expected method=auto from oauth_key declaration, got: {out}");
    let (code, out) = run(&["login"]);
    assert_eq!(code, 0, "bare `mare login` must resolve oauth provider via D.all_providers(): {out}");
    assert!(out.contains("acme-method=auto"), "expected bare `mare login` to select acme with method=auto, got: {out}");
    let (code, out) = run(&["login", "acme", "--device-auth"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("acme-method=device"), "{out}");

    // TTY --with-api-key hint must derive env/provider from provider declarations rather than hardcoding openai.
    local(async {
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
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
    let (code, out) = run(&["login", "acme"]);
    assert_ne!(code, 0, "erroring login/cli handler must return non-zero exit code; stdout={out}");
}

/// mare.provider{ proxy }: the request goes through that proxy; NO_PROXY still applies
/// (reqwest's own NoProxy, SPEC §2).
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
