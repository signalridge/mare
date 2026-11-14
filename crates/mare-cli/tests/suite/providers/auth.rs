//! Credentials: key helpers, OAuth and refresh tokens, auth.json.

use super::*;

mod refresh_owner;

#[tokio::test]
async fn a_key_helper_runs_once_per_interval_and_again_after_a_401() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let n = env.cwd.join("helper-runs");
        let cmd = format!("n=$(( $(cat '{0}' 2>/dev/null || echo 0) + 1 )); echo $n > '{0}'; echo key-$n", n.display());
        server.route("/compat", vec![Resp::sse(fixture("openai-compat.sse")), Resp::status(401, r#"{"error":{"message":"expired"}}"#), Resp::sse(fixture("openai-compat.sse"))]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "providers": { "deepseek": { "api_key": { "cmd": ["sh", "-c", cmd], "refresh_interval_ms": 600000 } } } }),
        )
        .await;
        assert_fixture_message("compat", &stream(&h, "deepseek/deepseek-reasoner").await, 0);
        // the cached key is rejected: the helper runs again and the request is retried once
        assert_fixture_message("compat", &stream(&h, "deepseek/deepseek-reasoner").await, 0);
        let auth: Vec<String> = server.requests().iter().filter_map(|r| r.header("authorization").map(str::to_string)).collect();
        assert_eq!(auth, ["Bearer key-1", "Bearer key-1", "Bearer key-2"], "cached within the interval, refreshed on 401");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn concurrent_oauth_refreshes_spend_the_refresh_token_once() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let base = server.base.clone();
        server.route("/auth/oauth/token", vec![Resp::status(200, r#"{"access_token":"new-access","refresh_token":"r2","expires_in":3600}"#)]);
        server.route("/codex", vec![Resp::sse(fixture("openai-responses.sse"))]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "plugins": { "provider-openai": { "codex_base_url": format!("{base}/codex"), "auth_base_url": format!("{base}/auth") } } }),
        )
        .await;
        // an expired ChatGPT login; two requests (e.g. two sub-agents) need a refresh at once
        let both: mlua::Value = eval(
            &h,
            r#"
mare.fs.write(mare.paths.auth, mare.json.encode({ ["openai-codex"] = { type = "oauth", access = "old", refresh = "r1", expires = 0, account_id = "acct" } }), { mode = 384 })
local m = assert(LLM:resolve(nil, "openai/gpt-6.1-terra"))
local done = 0
local tx, rx = mare.task.channel()
for _ = 1, 2 do
  mare.task.spawn(function()
    local ok, msg = pcall(LLM.stream, LLM, nil, { model = m, messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)
    tx:send(ok and msg.stop_reason ~= "error" or tostring(ok and msg.error or msg))
  end)
end
local a, b = rx:recv(), rx:recv()
return (a == true and b == true) or (tostring(a) .. " | " .. tostring(b))
"#,
        )
        .await;
        assert!(matches!(both, mlua::Value::Boolean(true)), "both requests succeed: {both:?}");
        assert_eq!(server.count("/auth/oauth/token"), 1, "the second waiter re-reads the refreshed token instead of spending r1 again");
        let auths: Vec<String> = server.requests().iter().filter(|r| r.path.starts_with("/codex")).filter_map(|r| r.header("authorization").map(str::to_string)).collect();
        assert_eq!(auths, ["Bearer new-access", "Bearer new-access"]);
        h.shutdown().await;
    })
    .await
}

/// provider-openai pointed at the mock server's ChatGPT (`/codex`) and auth (`/auth`) routes.
async fn codex_host(env: &mut TestEnv, server: &MockServer) -> Arc<Host> {
    let base = server.base.clone();
    let h = provider_host(
        env,
        server,
        json!({ "plugins": { "provider-openai": { "codex_base_url": format!("{base}/codex"), "auth_base_url": format!("{base}/auth") } } }),
    )
    .await;
    expose(&h);
    h
}

/// Lua: write auth.json with one ChatGPT login.
const WRITE_LOGIN: &str = r#"
function LOGIN(access, refresh, expires, account)
  mare.fs.write(mare.paths.auth, mare.json.encode({ ["openai-codex"] = {
    type = "oauth", access = access, refresh = refresh, expires = expires, account_id = account } }), { mode = 384 })
end
function ASK()
  local m = assert(LLM:resolve(nil, "openai/gpt-6.1-terra"))
  local ok, msg = pcall(LLM.stream, LLM, nil, { model = m,
    messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)
  if not ok then return type(msg) == "table" and (msg.message or mare.json.encode(msg)) or tostring(msg) end
  return msg.stop_reason == "error" and tostring(msg.error) or "ok"
end
"#;

fn codex_auths(server: &MockServer) -> Vec<String> {
    server
        .requests()
        .iter()
        .filter(|r| r.path.starts_with("/codex"))
        .filter_map(|r| r.header("authorization").map(str::to_string))
        .collect()
}

/// A refresh token the server says was already used, or revoked, is named as such (Codex
/// login/src/auth/manager.rs:1383-1401) — log in again; it is not retried.
#[tokio::test]
async fn a_used_or_revoked_refresh_token_says_so() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/auth/oauth/token",
            vec![
                Resp::status(400, r#"{"error":{"code":"refresh_token_reused","message":"x"}}"#),
                Resp::status(400, r#"{"error":"refresh_token_invalidated"}"#),
            ],
        );
        server.route("/codex", vec![Resp::sse(fixture("openai-responses.sse"))]);
        let h = codex_host(&mut env, &server).await;
        exec(&h, WRITE_LOGIN).await;
        let used: String = eval(&h, r#"LOGIN("old", "r1", 0, "acct"); return ASK()"#).await;
        assert!(used.contains("refresh token was already used"), "{used}");
        let revoked: String = eval(&h, r#"LOGIN("old", "r1", 0, "acct"); return ASK()"#).await;
        assert!(revoked.contains("refresh token was revoked"), "{revoked}");
        assert_eq!(server.count("/auth/oauth/token"), 2, "one refresh attempt each, no retry");
        assert_eq!(server.count("/codex"), 0);
        h.shutdown().await;
    })
    .await
}

/// While a refresh waited for the auth lock, another process logged in to a different account:
/// the refresh is refused instead of spending the other account's token (Codex manager.rs:1715).
#[tokio::test]
async fn a_refresh_checks_the_account_after_waiting_for_the_lock() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/auth/oauth/token",
            vec![Resp::status(200, r#"{"access_token":"new","refresh_token":"r2","expires_in":3600}"#)],
        );
        server.route("/codex", vec![Resp::sse(fixture("openai-responses.sse"))]);
        let h = codex_host(&mut env, &server).await;
        exec(&h, WRITE_LOGIN).await;
        let res: String = eval(
            &h,
            r#"
LOGIN("old", "r1", 0, "acct-a")
local lock_file = mare.lock.file
local guard = lock_file(mare.paths.auth .. ".lock", { timeout_ms = 5000 })
-- the refresh reads the account and then asks for the lock; wait for that ask (it can only be
-- granted after the release below), not for a fixed time that a loaded machine can overrun
local asked_tx, asked_rx = mare.task.channel()
mare.lock.file = function(...) asked_tx:send(true); return lock_file(...) end
local tx, rx = mare.task.channel()
mare.task.spawn(function() tx:send(ASK()) end)
asked_rx:recv()
mare.lock.file = lock_file
LOGIN("other", "rb", 0, "acct-b")
guard:release()
return rx:recv()"#,
        )
        .await;
        assert!(res.contains("signed in to another account"), "{res}");
        assert_eq!(server.count("/auth/oauth/token"), 0);
        h.shutdown().await;
    })
    .await
}

/// On a 401, auth.json is read again before refreshing (Codex manager.rs:1576-1590): a token
/// another process rotated meanwhile is used as is; only an unchanged one is refreshed.
#[tokio::test]
async fn a_401_rereads_auth_json_before_refreshing() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/auth/oauth/token",
            vec![Resp::status(200, r#"{"access_token":"refreshed","refresh_token":"r2","expires_in":3600}"#)],
        );
        let unauthorized = r#"{"error":{"message":"token expired"}}"#;
        server.route(
            "/codex",
            vec![
                Resp::status(401, unauthorized),
                Resp::sse(fixture("openai-responses.sse")),
                Resp::status(401, unauthorized),
                Resp::sse(fixture("openai-responses.sse")),
            ],
        );
        let h = codex_host(&mut env, &server).await;
        exec(&h, WRITE_LOGIN).await;
        // another process rotates the token while the first request is in flight
        let res: String = eval(
            &h,
            r#"
LOGIN("old", "r1", mare.task.now() + 3600000, "acct")
local rotated = false
C:on_local("provider/request", function(w)
  if not rotated then rotated = true; LOGIN("rotated", "r9", mare.task.now() + 3600000, "acct") end
  return w
end)
return ASK()"#,
        )
        .await;
        assert_eq!(res, "ok");
        assert_eq!(codex_auths(&server), ["Bearer old", "Bearer rotated"]);
        assert_eq!(server.count("/auth/oauth/token"), 0, "the rotated token is used, not refreshed again");
        // unchanged on disk: the rejected token is refreshed, then the request retried once
        let res: String = eval(&h, r#"LOGIN("old", "r1", mare.task.now() + 3600000, "acct"); return ASK()"#).await;
        assert_eq!(res, "ok");
        assert_eq!(codex_auths(&server)[2..], ["Bearer old", "Bearer refreshed"]);
        assert_eq!(server.count("/auth/oauth/token"), 1);
        h.shutdown().await;
    })
    .await
}
