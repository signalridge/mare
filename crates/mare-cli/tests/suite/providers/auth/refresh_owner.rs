//! Only fake OAuth endpoints and TestEnv auth.json; exercise remote dispatch before cancellation.
use super::*;

#[tokio::test]
async fn dispatched_oauth_refresh_persists_rotation_after_prepare_waiter_cancels() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let release = Arc::new(tokio::sync::Notify::new());
        server.route(
            "/auth/oauth/token",
            vec![
                Resp::status(
                    200,
                    r#"{"access_token":"rotated-access","refresh_token":"rotated-refresh","expires_in":3600}"#,
                )
                .hold(release.clone()),
            ],
        );
        let h = codex_host(&mut env, &server).await;
        exec(&h, WRITE_LOGIN).await;
        exec(
            &h,
            r#"
            LOGIN('expired','initial-refresh',0,'fixture-account')
            CANCEL=mare.task.token()
            PREPARE=mare.task.spawn(function()
                OK,WHY=LLM:prepare(LLM:resolve('openai/gpt-6.1-terra'),{cancel=CANCEL})
            end)
        "#,
        )
        .await;
        wait_until(5, "fake OAuth refresh dispatch", || async { server.count("/auth/oauth/token") == 1 }).await;
        exec(&h, "CANCEL:cancel(); PREPARE:wait(); assert(not OK and WHY:find('cancelled',1,true))").await;
        release.notify_one();
        wait_until(5, "rotation saved after waiter cancellation", || {
            let h = h.clone();
            async move {
                eval::<bool>(&h, "local a=LLM:auth_get('openai-codex'); return a and a.refresh=='rotated-refresh'")
                    .await
            }
        })
        .await;
        assert_eq!(server.count("/auth/oauth/token"), 1);
        exec(&h, "local g=mare.lock.file(mare.paths.auth..'.lock',{timeout_ms=100}); g:release()").await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_274_graceful_shutdown_drains_dispatched_oauth_refresh() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let release = Arc::new(tokio::sync::Notify::new());
        server.route(
            "/auth/oauth/token",
            vec![
                Resp::status(
                    200,
                    r#"{"access_token":"rotated-access","refresh_token":"rotated-refresh","expires_in":3600}"#,
                )
                .hold(release.clone()),
            ],
        );
        let h = codex_host(&mut env, &server).await;
        exec(&h, WRITE_LOGIN).await;
        let auth_path = std::path::PathBuf::from(eval::<String>(&h, "return mare.paths.auth").await);
        exec(
            &h,
            r#"
            LOGIN('expired','initial-refresh',0,'fixture-account')
            CANCEL = mare.task.token()
            PREPARE = mare.task.spawn(function()
                OK, WHY = LLM:prepare(LLM:resolve('openai/gpt-6.1-terra'), { cancel = CANCEL })
            end)
        "#,
        )
        .await;
        wait_until(5, "OAuth refresh dispatched to token endpoint", || async {
            server.count("/auth/oauth/token") == 1
        })
        .await;

        // Release the delayed token response once `app/shutdown` is observed (and after yielding
        // so `llm`'s shutdown handler enters `drain_refreshes`).
        let shutdown_seen = Arc::new(tokio::sync::Notify::new());
        let seen_cb = shutdown_seen.clone();
        let cb = h
            .lua()
            .create_function(move |_, ()| {
                seen_cb.notify_one();
                Ok(())
            })
            .unwrap();
        h.lua().globals().set("SIGNAL_SHUTDOWN", cb).unwrap();
        exec(&h, r#"C.cordis:on("app/shutdown", function() SIGNAL_SHUTDOWN() end, { prepend = true })"#).await;
        let rel = release.clone();
        tokio::task::spawn_local(async move {
            shutdown_seen.notified().await;
            tokio::task::yield_now().await;
            rel.notify_one();
        });

        let t0 = std::time::Instant::now();
        h.shutdown().await;
        let elapsed = t0.elapsed();

        let raw = std::fs::read_to_string(&auth_path).unwrap();
        let saved: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            saved["openai-codex"]["refresh"], "rotated-refresh",
            "graceful shutdown returned after {:?} without draining dispatched OAuth refresh rotation: {saved}",
            elapsed
        );
    })
    .await
}

#[tokio::test]
async fn new_oauth_refresh_is_rejected_once_shutdown_starts() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/auth/oauth/token",
            vec![Resp::status(
                200,
                r#"{"access_token":"late-access","refresh_token":"late-refresh","expires_in":3600}"#,
            )],
        );
        let h = codex_host(&mut env, &server).await;
        exec(&h, WRITE_LOGIN).await;
        exec(&h, "LOGIN('expired','initial-refresh',0,'fixture-account')").await;
        h.emit_json("app/shutdown", json!({})).await;
        let (ok, why): (bool, String) = eval(
            &h,
            r#"
            local ok, why = LLM:prepare(LLM:resolve('openai/gpt-6.1-terra'))
            return ok == true, tostring(why)
            "#,
        )
        .await;
        h.shutdown().await;
        assert!(!ok, "OAuth refresh must be rejected once shutdown starts");
        assert!(why.contains("shutting down"), "expected shutdown rejection reason, got: {why}");
        assert_eq!(server.count("/auth/oauth/token"), 0, "must not dispatch token exchange after shutdown starts");
    })
    .await
}

#[tokio::test]
async fn old_oauth_response_cannot_overwrite_logout_or_a_new_credential_generation() {
    local(async {
        for replacement in ["logout", "same-account", "other-account"] {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            let release = Arc::new(tokio::sync::Notify::new());
            server.route(
                "/auth/oauth/token",
                vec![
                    Resp::status(
                        200,
                        r#"{"access_token":"stale-response","refresh_token":"stale-rotation","expires_in":3600}"#,
                    )
                    .hold(release.clone()),
                ],
            );
            let h = codex_host(&mut env, &server).await;
            exec(&h, WRITE_LOGIN).await;
            exec(
                &h,
                r#"
                LOGIN('expired','initial-refresh',0,'fixture-account')
                CANCEL=mare.task.token()
                PREPARE=mare.task.spawn(function()
                    OK,WHY=LLM:prepare(LLM:resolve('openai/gpt-6.1-terra'),{cancel=CANCEL})
                end)
            "#,
            )
            .await;
            wait_until(5, "refresh held after dispatch", || async { server.count("/auth/oauth/token") == 1 }).await;
            exec(&h, "CANCEL:cancel(); PREPARE:wait(); assert(not OK)").await;
            // Simulate another credential writer changing the file while this HTTP response is
            // held. The CAS must re-read persisted data, including a same-account new login.
            global(&h, "REPLACEMENT", replacement);
            exec(
                &h,
                r#"
                if REPLACEMENT=='logout' then
                    mare.fs.write(mare.paths.auth, mare.json.encode({ version = 1 }),{mode=384})
                else
                    LOGIN('replacement-access','replacement-refresh',mare.task.now()+3600000,
                        REPLACEMENT=='same-account' and 'fixture-account' or 'different-account')
                end
            "#,
            )
            .await;
            release.notify_one();
            exec(
                &h,
                r#"
                local g=mare.lock.file(mare.paths.auth..'.lock',{timeout_ms=5000}); g:release()
                local a=LLM:auth_get('openai-codex')
                if REPLACEMENT=='logout' then assert(a==nil)
                else assert(a.access=='replacement-access' and a.refresh=='replacement-refresh') end
            "#,
            )
            .await;
            assert_eq!(server.count("/auth/oauth/token"), 1);
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn oauth_owner_preserves_permanent_and_temporary_refresh_classification() {
    local(async {
        for permanent in [true,false] {
            let mut env=TestEnv::new().await;
            let server=MockServer::start().await;
            server.route("/auth/oauth/token",if permanent {
                vec![Resp::status(400,r#"{"error":"refresh_token_reused"}"#)]
            } else {
                vec![Resp::status(503,r#"{"error":"temporary"}"#).header("retry-after","0"),
                    Resp::status(200,r#"{"access_token":"recovered-access","refresh_token":"recovered-refresh","expires_in":3600}"#)]
            });
            let h=codex_host(&mut env,&server).await;
            exec(&h,WRITE_LOGIN).await;
            exec(&h,"LOGIN('expired','initial-refresh',0,'fixture-account')").await;
            let (ready,reason):(bool,Option<String>)=eval(&h,
                "return LLM:prepare(LLM:resolve('openai/gpt-6.1-terra'))").await;
            if permanent {
                assert!(!ready && reason.as_deref().is_some_and(|r|r.contains("refresh token was already used")),"{reason:?}");
                assert_eq!(server.count("/auth/oauth/token"),1);
                assert_eq!(eval::<String>(&h,"return LLM:auth_get('openai-codex').refresh").await,"initial-refresh");
            } else {
                assert!(ready,"{reason:?}");
                assert_eq!(server.count("/auth/oauth/token"),2);
                assert_eq!(eval::<String>(&h,"return LLM:auth_get('openai-codex').refresh").await,"recovered-refresh");
            }
            h.shutdown().await;
        }
    }).await
}

#[tokio::test]
async fn ordinary_auth_writers_serialize_after_an_inflight_refresh_owner() {
    local(async {
        for logout in [true,false] {
            let mut env=TestEnv::new().await;
            let server=MockServer::start().await;
            let release=Arc::new(tokio::sync::Notify::new());
            server.route("/auth/oauth/token",vec![Resp::status(200,
                r#"{"access_token":"rotation","refresh_token":"rotation-refresh","expires_in":3600}"#)
                .hold(release.clone())]);
            server.route("/auth/oauth/revoke",vec![Resp::status(200,"{}")]);
            let h=codex_host(&mut env,&server).await;
            exec(&h,WRITE_LOGIN).await;
            exec(&h,r#"
                LOGIN('expired','initial-refresh',0,'fixture-account')
                CANCEL=mare.task.token()
                PREPARE=mare.task.spawn(function()
                    OK=LLM:prepare(LLM:resolve('openai/gpt-6.1-terra'),{cancel=CANCEL})
                end)
            "#).await;
            wait_until(5,"inflight owner holding auth lock",||async {server.count("/auth/oauth/token")==1}).await;
            exec(&h,"CANCEL:cancel(); PREPARE:wait(); assert(not OK)").await;
            global(&h,"LOGOUT",logout);
            exec(&h,r#"
                WRITER=mare.task.spawn(function()
                    if LOGOUT then LLM:logout('openai')
                    else LLM:auth_set('openai-codex',{
                        type='oauth',access='new-login',refresh='new-login-refresh',
                        expires=mare.task.now()+3600000,account_id='new-account'}) end
                end)
            "#).await;
            release.notify_one();
            exec(&h,r#"
                WRITER:wait()
                local a=LLM:auth_get('openai-codex')
                if LOGOUT then assert(a==nil)
                else assert(a.access=='new-login' and a.refresh=='new-login-refresh' and a.account_id=='new-account') end
            "#).await;
            assert_eq!(server.count("/auth/oauth/token"),1);
            h.shutdown().await;
        }
    }).await
}

#[tokio::test]
async fn cancelled_oauth_lock_waiter_never_dispatches_a_refresh() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/auth/oauth/token",
            vec![Resp::status(
                200,
                r#"{"access_token":"must-not-send","refresh_token":"must-not-send","expires_in":3600}"#,
            )],
        );
        let h = codex_host(&mut env, &server).await;
        exec(&h, WRITE_LOGIN).await;
        let lock_path = eval::<String>(&h, "return mare.paths.auth..'.lock'").await;
        let contended = mare_shared::private::testing::watch_contended(std::path::Path::new(&lock_path));
        exec(
            &h,
            r#"
            LOGIN('expired','initial-refresh',0,'fixture-account')
            LOCK_FILE=mare.lock.file
            GUARD=LOCK_FILE(mare.paths.auth..'.lock',{timeout_ms=1000})
            local finished_tx,finished_rx=mare.task.channel()
            FINISHED_RX=finished_rx
            mare.lock.file=function(...)
                local ok,result=pcall(LOCK_FILE,...)
                finished_tx:send({ok=ok,result=tostring(result)})
                if not ok then error(result,0) end
                return result
            end
            CANCEL=mare.task.token()
            PREPARE=mare.task.spawn(function()
                READY,REASON=LLM:prepare(LLM:resolve('openai/gpt-6.1-terra'),{cancel=CANCEL})
            end)
        "#,
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(5), contended.wait())
            .await
            .expect("second caller never reached contended filelock wait before timeout");
        exec(
            &h,
            r#"
            assert(FINISHED_RX:try_recv()==nil,'lock_file returned before cancel')
            CANCEL:cancel(); PREPARE:wait()
            local lock_res=FINISHED_RX:recv() -- the independent owner actually left its lock wait
            assert(not lock_res.ok and (lock_res.result:find('aborted',1,true) or lock_res.result:find('cancelled',1,true)),lock_res.result)
            assert(not READY and REASON:find('cancelled',1,true))
            mare.lock.file=LOCK_FILE
            GUARD:release()
        "#,
        )
        .await;
        assert_eq!(server.count("/auth/oauth/token"), 0);
        assert_eq!(eval::<String>(&h, "return LLM:auth_get('openai-codex').refresh").await, "initial-refresh");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn lock_waiter_released_during_agent_tree_drain_never_dispatches_oauth_refresh() {
    local(async {
        let env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/auth/oauth/token",
            vec![Resp::status(
                200,
                r#"{"access_token":"late-drain-access","refresh_token":"late-drain-refresh","expires_in":3600}"#,
            )],
        );
        // A child-only plugin that stalls agent_tree drain in Host::shutdown_report() until the
        // parent writes `release-child`, holding shutdown in the window after host cancel and
        // before parent `app/shutdown`.
        let pdir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&pdir).unwrap();
        let child_started = env.cwd.join("child-started");
        let child_in_shutdown = env.cwd.join("child-in-shutdown");
        let release_child = env.cwd.join("release-child");
        std::fs::write(
            pdir.join("hold-child-drain.lua"),
            r#"
            return {
                name = "hold-child-drain",
                apply = function(ctx)
                    if mare.mode ~= "child" then
                        return
                    end
                    ctx:on("turn/started", function()
                        assert(mare.fs.write(mare.cwd .. "/child-started", "yes"))
                    end)
                    ctx:on("app/shutdown", function()
                        assert(mare.fs.write(mare.cwd .. "/child-in-shutdown", "yes"))
                        while not mare.fs.stat(mare.cwd .. "/release-child") do
                            mare.task.sleep(10)
                        end
                    end)
                end,
            }
            "#,
        )
        .unwrap();

        let base = server.base.clone();
        let h = env
            .host()
            .user_plugins()
            .builtins(&["subagent", "agents"])
            .faux(json!([{ "text": "done", "delay_ms": 60000 }]))
            .config(json!({
                "shutdown_grace_ms": 5000,
                "plugins": {
                    "permissions": { "enabled": false },
                    "provider-openai": {
                        "codex_base_url": format!("{base}/codex"),
                        "auth_base_url": format!("{base}/auth")
                    },
                    "llm": { "retry_base_ms": 1 }
                }
            }))
            .build()
            .await;
        expose(&h);
        global(&h, "LLM", h.service_table("llm").unwrap());
        exec(&h, WRITE_LOGIN).await;

        let lock_path = eval::<String>(&h, "return mare.paths.auth..'.lock'").await;
        let contended = mare_shared::private::testing::watch_contended(std::path::Path::new(&lock_path));
        exec(
            &h,
            r#"
            LOGIN('expired', 'initial-refresh', 0, 'fixture-account')
            APP_SHUTDOWN_SEEN = false
            C.cordis:on("app/shutdown", function()
                APP_SHUTDOWN_SEEN = true
            end)
            GUARD = mare.lock.file(mare.paths.auth .. ".lock", { timeout_ms = 5000 })
            PREPARE = mare.task.spawn(function()
                READY, WHY = LLM:prepare(LLM:resolve("openai/gpt-6.1-terra"))
            end)
            CHILD = mare.subagent.start({ prompt = "hold during shutdown", no_session = true })
            "#,
        )
        .await;

        tokio::time::timeout(std::time::Duration::from_secs(5), contended.wait())
            .await
            .expect("refresh owner never reached contended auth lock wait");
        wait_until(5, "child subagent started", || {
            let child_started = child_started.clone();
            async move { child_started.exists() }
        })
        .await;

        // Begin graceful shutdown; it cancels the host token immediately and blocks in
        // agent_tree::Scope::drain() before parent `app/shutdown` is emitted.
        let h_shut = h.clone();
        let shut = tokio::task::spawn_local(async move { h_shut.shutdown().await });

        wait_until(5, "shutdown entered agent_tree drain", || {
            let child_in_shutdown = child_in_shutdown.clone();
            async move { child_in_shutdown.exists() }
        })
        .await;
        let (host_shutting_down, app_shutdown_seen): (bool, bool) =
            eval(&h, "return mare.is_shutting_down(), APP_SHUTDOWN_SEEN").await;
        assert!(host_shutting_down, "mare.is_shutting_down() must be true during agent_tree drain");
        assert!(!app_shutdown_seen, "parent app/shutdown must not have fired while agent_tree is draining");

        // Release the credential lock during the agent-tree drain window; the waiting refresh
        // owner must see host shutdown before dispatching and avoid any OAuth token exchange.
        exec(&h, "GUARD:release(); PREPARE:wait()").await;

        let (ready, why, app_shutdown_still_false): (bool, String, bool) =
            eval(&h, "return READY == true, tostring(WHY), not APP_SHUTDOWN_SEEN").await;
        assert!(!ready, "lock waiter released during tree drain must be rejected");
        assert!(why.contains("shutting down"), "expected shutdown rejection reason, got: {why}");
        assert!(app_shutdown_still_false, "rejection must occur before parent app/shutdown fires");
        assert_eq!(server.count("/auth/oauth/token"), 0, "must not dispatch token exchange during tree drain");

        std::fs::write(&release_child, "go").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), shut).await.expect("shutdown timed out").unwrap();
        assert_eq!(server.count("/auth/oauth/token"), 0);
    })
    .await
}

<<<<<<< HEAD
#[cfg(unix)]
#[tokio::test]
async fn credential_lock_shared_across_symlink_alias_and_first_creation() {
    use std::os::unix::fs::symlink;
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let release = Arc::new(tokio::sync::Notify::new());
        server.route(
            "/auth/oauth/token",
            vec![
                Resp::status(
                    200,
                    r#"{"access_token":"rotated-access","refresh_token":"rotated-refresh","expires_in":3600}"#,
                )
                .hold(release.clone()),
            ],
        );

        // Part 1: existing auth.json aliased via file symlink (refresh vs login/auth_set & logout).
        let home1 = env.home.path().join("home1");
        let home2 = env.home.path().join("home2");
        std::fs::create_dir_all(home1.join("config")).unwrap();
        std::fs::create_dir_all(home2.join("config")).unwrap();

        env.set_var("MARE_HOME", &home1);
        let h1 = codex_host(&mut env, &server).await;
        exec(&h1, WRITE_LOGIN).await;
        exec(&h1, "LOGIN('expired','initial-refresh',0,'fixture-account')").await;

        let real_auth = std::path::PathBuf::from(eval::<String>(&h1, "return mare.paths.auth").await);
        let alias_auth = home2.join("config/auth.json");
        let _ = std::fs::remove_file(&alias_auth);
        symlink(&real_auth, &alias_auth).unwrap();

        env.set_var("MARE_HOME", &home2);
        let h2 = codex_host(&mut env, &server).await;
        let h2_auth = std::path::PathBuf::from(eval::<String>(&h2, "return mare.paths.auth").await);
        assert_ne!(real_auth, h2_auth, "hosts must have distinct logical auth paths");

        // Host 1 starts an OAuth refresh and holds the credential lock at the mock token endpoint.
        exec(
            &h1,
            r#"
            PREPARE = mare.task.spawn(function()
                OK1, WHY1 = LLM:prepare(LLM:resolve("openai/gpt-6.1-terra"))
            end)
            "#,
        )
        .await;
        wait_until(5, "Host 1 dispatched OAuth refresh", || async { server.count("/auth/oauth/token") == 1 }).await;

        // While Host 1 holds the lock, Host 2 writing through the symlink alias must block until cancelled.
        let (h2_wrote, h2_err): (bool, String) = eval(
            &h2,
            r#"
            local cancel = mare.task.token()
            mare.task.spawn(function() mare.task.sleep(250); cancel:cancel() end)
            local ok, err = pcall(LLM.auth_set, LLM, "anthropic", { type = "api_key", key = "sk-alias" }, { cancel = cancel })
            return ok, tostring(err)
            "#,
        )
        .await;
        assert!(
            !h2_wrote,
            "Host 2 wrote through symlink alias to the same physical auth.json concurrently while Host 1 held the credential lock (err={h2_err})"
        );

        // Start a concurrent logout on Host 2 while Host 1 still holds the lock; it must wait until release.
        exec(
            &h2,
            r#"
            LOGOUT_DONE = false
            LOGOUT_TASK = mare.task.spawn(function()
                LLM:logout("openai")
                LOGOUT_DONE = true
            end)
            mare.task.sleep(150)
            "#,
        )
        .await;
        assert!(
            !eval::<bool>(&h2, "return LOGOUT_DONE").await,
            "Host 2 logout through symlink alias must wait while Host 1 holds the credential lock"
        );

        release.notify_one();
        exec(&h1, "PREPARE:wait(); assert(OK1 == true, tostring(WHY1))").await;
        exec(&h2, "LOGOUT_TASK:wait(); assert(LOGOUT_DONE == true)").await;
        h1.shutdown().await;
        h2.shutdown().await;

        // Part 2: first creation through a symlinked parent directory (auth.json does not exist yet).
        let real_home = env.home.path().join("first-real");
        let alias_home = env.home.path().join("first-alias");
        std::fs::create_dir_all(&real_home).unwrap();
        symlink(&real_home, &alias_home).unwrap();

        env.set_var("MARE_HOME", &real_home);
        let ha = env.host().no_session().build().await;
        env.set_var("MARE_HOME", &alias_home);
        let hb = env.host().no_session().build().await;
        global(&ha, "LLM", ha.service_table("llm").unwrap());
        global(&hb, "LLM", hb.service_table("llm").unwrap());
        let real_auth_new = std::path::PathBuf::from(eval::<String>(&ha, "return mare.paths.auth").await);
        assert!(!real_auth_new.exists(), "auth.json must not exist before first creation");

        exec(&ha, "GUARD = mare.lock.file(mare.fs.realpath(mare.paths.auth) .. '.lock', { timeout_ms = 5000 })").await;
        let (hb_wrote, hb_err): (bool, String) = eval(
            &hb,
            r#"
            local cancel = mare.task.token()
            mare.task.spawn(function() mare.task.sleep(250); cancel:cancel() end)
            local ok, err = pcall(LLM.auth_set, LLM, "anthropic", { type = "api_key", key = "sk-first" }, { cancel = cancel })
            return ok, tostring(err)
            "#,
        )
        .await;
        exec(&ha, "GUARD:release()").await;
        assert!(
            !hb_wrote,
            "Host B wrote during first creation through symlinked config dir while Host A held the resolved lock (err={hb_err})"
        );
        exec(&hb, r#"LLM:auth_set("anthropic", { type = "api_key", key = "sk-first" })"#).await;
        assert!(real_auth_new.exists(), "first creation must write through to physical auth.json");
        ha.shutdown().await;
        hb.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_402_shutdown_cancelled_lock_wait_refuses_prepare_even_when_budget_exhausted() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/auth/oauth/token",
            vec![Resp::status(
                200,
                r#"{"access_token":"must-not-send","refresh_token":"must-not-send","expires_in":3600}"#,
            )],
        );
        let h = codex_host(&mut env, &server).await;
        exec(&h, WRITE_LOGIN).await;
        let lock_path = eval::<String>(&h, "return (mare.fs.realpath(mare.paths.auth) or mare.paths.auth)..'.lock'").await;
        let contended = mare_shared::private::testing::watch_contended(std::path::Path::new(&lock_path));
        // Hold the auth lock so `LLM:prepare` waits in `mare.lock.file`, advance clock past
        // prepare's 5000ms retry budget before `app/shutdown` fires `D.drain_refreshes()` and
        // cancels `flight.admission`, then verify `LLM:prepare` REFUSES instead of letting the
        // request proceed.
        exec(
            &h,
            r#"
            LOGIN('expired', 'initial-refresh', 0, 'fixture-account')
            local lock_target = (mare.fs.realpath(mare.paths.auth) or mare.paths.auth) .. ".lock"
            GUARD = mare.lock.file(lock_target, { timeout_ms = 5000 })
            NOW = 1000
            mare.task.clock = function() return NOW end
            PREPARE = mare.task.spawn(function()
                READY, WHY = LLM:prepare(LLM:resolve("openai/gpt-6.1-terra"))
            end)
            "#,
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(5), contended.wait())
            .await
            .expect("refresh owner never reached contended auth lock wait");

        // Exhaust prepare's retry budget while lock wait is blocked, then emit app/shutdown.
        exec(&h, "NOW = 20000").await;
        h.emit_json("app/shutdown", json!({})).await;
        exec(&h, "PREPARE:wait(); GUARD:release()").await;

        let (ready, why): (bool, String) = eval(&h, "return READY == true, tostring(WHY)").await;
        assert!(!ready, "shutdown-cancelled lock wait must refuse prepare, not let request proceed: {why}");
        assert!(why.contains("shutting down"), "expected shutdown refusal reason, got: {why}");
        assert_eq!(server.count("/auth/oauth/token"), 0);
        h.shutdown().await;
    })
    .await
}
