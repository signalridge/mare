use super::*;

/// `mare.http.request` from inside a tool call with this sandbox `network` table (Lua source).
const IN_TOOL: &str = r#"
    local function in_tool(network, url)
        local ctx = { sandbox = { level = "workspace-write", network = network } }
        local ok, r = mare.exec.run(ctx, function()
            return pcall(function() return mare.http.request({ url = url }):text() end)
        end)
        return ok, tostring(r), ctx.denials and ctx.denials[1] and ctx.denials[1].host or ""
    end
"#;

#[tokio::test]
async fn http_redirects_are_reauthorized_every_hop() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let (port, _) = http_server("http://evil.test/steal".into());
        fake_dns(&["good.test", "evil.test"]);
        global(&h, "URL", format!("http://good.test:{port}/redirect"));
        let (ok, err, denied): (bool, String, String) =
            eval(&h, &format!(r#"{IN_TOOL} return in_tool({{ allow = {{ "good.test" }}, allow_local = true }}, URL)"#))
                .await;
        mare_binding::netauth::set_resolver_override(None);
        assert!(!ok && err.contains("evil.test") && err.contains("not in the network allow list"), "{err}");
        assert_eq!(denied, "evil.test", "the refused hop is recorded as evidence");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn http_names_resolving_to_private_addresses_are_blocked_and_connections_pinned() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let (port, hosts) = http_server(String::new());
        fake_dns(&["rebind.test"]);
        global(&h, "URL", format!("http://rebind.test:{port}/"));
        let (blocked, err, ok, body): (bool, String, bool, String) = eval(
            &h,
            &format!(
                r#"{IN_TOOL}
                   local b, e = in_tool({{ allow = {{ "rebind.test" }} }}, URL)
                   local ok, body = in_tool({{ allow = {{ "rebind.test" }}, allow_local = true }}, URL)
                   return not b, e, ok, body"#
            ),
        )
        .await;
        mare_binding::netauth::set_resolver_override(None);
        assert!(blocked && err.contains("resolves to a local/private address"), "{err}");
        // rebind.test only exists in the authorization layer's resolution: reaching the server
        // proves the connection used the checked address (no second, unchecked lookup)
        assert!(ok && body == "ok", "{body}");
        assert_eq!(hosts.lock().unwrap().as_slice(), [format!("rebind.test:{port}")]);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn http_redirect_policy_and_final_url_are_public() {
    local(async {
        let env = TestEnv::new().await;
        let (target, hits) = http_server("/plain".into());
        let (port, _) = http_server(format!("http://127.0.0.1:{target}/plain"));
        let (cred_port, _) = http_server(format!("http://other:secret@127.0.0.1:{target}/plain"));
        let h = env.host().no_session().build().await;
        global(&h, "URL", format!("http://127.0.0.1:{port}/redirect"));
        global(&h, "CRED_URL", format!("http://user:pass@127.0.0.1:{cred_port}/redirect"));
        let (status, manual_url, final_url, cred_final_url, blocked, zero): (u16, String, String, String, String, String) =
            eval(
                &h,
                r#"
            local r = mare.http.request({ url = URL, redirect = "manual" })
            local status, url = r.status, r.url
            r:close()
            local f = mare.http.request({ url = URL })
            local final = f.url
            assert(f:text() == "ok")
            local cf = mare.http.request({ url = CRED_URL })
            local cred_final = cf.url
            assert(cf:text() == "ok")
            local ok, err = pcall(function() mare.http.request({ url = URL, redirect = "same-origin" }) end)
            assert(not ok)
            local ok2, err2 = pcall(function() mare.http.request({ url = URL, max_redirects = 0 }) end)
            assert(not ok2)
            return status, url, final, cred_final, tostring(err), tostring(err2)
        "#,
            )
            .await;
        assert_eq!(status, 302);
        assert_eq!(manual_url, format!("http://127.0.0.1:{port}/redirect"));
        assert_eq!(final_url, format!("http://127.0.0.1:{target}/plain"));
        assert_eq!(cred_final_url, format!("http://127.0.0.1:{target}/plain"));
        assert!(blocked.contains("redirect"), "{blocked}");
        assert!(zero.contains("redirect"), "{zero}");
        assert_eq!(hits.lock().unwrap().len(), 2);

        // Restricted network (send_authorized) also enforces redirect="manual", "same-origin", max_redirects, and userinfo stripping.
        fake_dns(&["good.test", "other.test"]);
        let (same_port, _) = http_server(format!("http://other.test:{target}/plain"));
        global(&h, "AUTH_URL", format!("http://user:pw@good.test:{same_port}/redirect"));
        let (ok_man, man_status, man_url, ok_same, same_err, ok_zero, zero_err, ok_follow, follow_url): (
            bool,
            u16,
            String,
            bool,
            String,
            bool,
            String,
            bool,
            String,
        ) = eval(
            &h,
            r#"
            local ctx = { sandbox = { level = "workspace-write", network = { allow = { "good.test", "other.test" }, allow_local = true } } }
            return mare.exec.run(ctx, function()
                local r = mare.http.request({ url = AUTH_URL, redirect = "manual" })
                local ms, mu = r.status, r.url
                r:close()
                local ok1, e1 = pcall(function() mare.http.request({ url = AUTH_URL, redirect = "same-origin" }) end)
                local ok2, e2 = pcall(function() mare.http.request({ url = AUTH_URL, max_redirects = 0 }) end)
                local f = mare.http.request({ url = AUTH_URL })
                local fu = f.url
                assert(f:text() == "ok")
                return true, ms, mu, ok1, tostring(e1), ok2, tostring(e2), true, fu
            end)
        "#,
        )
        .await;
        mare_binding::netauth::set_resolver_override(None);
        assert!(ok_man && man_status == 302 && man_url == format!("http://good.test:{same_port}/redirect"), "{man_url}");
        assert!(!ok_same && same_err.contains("cross-origin"), "{same_err}");
        assert!(!ok_zero && zero_err.contains("too many redirects"), "{zero_err}");
        assert!(ok_follow && follow_url == format!("http://other.test:{target}/plain"), "{follow_url}");
        h.shutdown().await;
    })
    .await
}

/// #1199: the Clash / V2Ray shell setup exports a SOCKS `ALL_PROXY` next to an HTTP
/// `HTTP_PROXY`. An `http://` request takes `HTTP_PROXY` and never the SOCKS value, so that value
/// must not fail it.
#[tokio::test]
async fn an_unused_socks_all_proxy_does_not_block_the_scheme_proxy() {
    local(async {
        let mut env = TestEnv::new().await;
        let (proxy_port, seen) = recording_http_proxy();
        env.set_var("HTTP_PROXY", format!("http://127.0.0.1:{proxy_port}"));
        env.set_var("ALL_PROXY", "socks5://127.0.0.1:1");
        env.set_var("NO_PROXY", "");
        let h = env.host().no_session().build().await;
        let got: String = eval(
            &h,
            r#"local ok, r = pcall(function() return mare.http.request({ url = "http://localhost:9/x" }):text() end)
            return tostring(ok) .. ":" .. tostring(r)"#,
        )
        .await;
        assert_eq!(got, "true:ok");
        assert_eq!(seen.lock().unwrap().clone(), ["GET http://localhost:9/x HTTP/1.1"]);
        h.shutdown().await;
    })
    .await
}

/// #1199: a request's own `proxy` turns the environment's proxies off, so a SOCKS `ALL_PROXY`
/// must not fail it, on the open path, under a restricted network, or on a followed redirect hop.
#[tokio::test]
async fn an_explicit_proxy_is_not_judged_by_the_proxy_environment() {
    local(async {
        let mut env = TestEnv::new().await;
        let (proxy_port, seen) = recording_http_proxy();
        let (redirect_port, redirected) = http_server("http://localhost:9/y".into());
        env.set_var("ALL_PROXY", "socks5://127.0.0.1:1");
        env.set_var("NO_PROXY", "");
        let h = env.host().no_session().build().await;
        global(&h, "PROXY", format!("http://127.0.0.1:{proxy_port}"));
        global(&h, "REDIRECT_PROXY", format!("http://127.0.0.1:{redirect_port}"));
        let got: String = eval(
            &h,
            r#"local function get() return mare.http.request({ url = "http://localhost:9/x", proxy = PROXY }):text() end
            local ctx = { sandbox = { level = "workspace-write", network = { allow = { "localhost" }, allow_local = true } } }
            local ok1, r1 = pcall(get)
            local ok2, r2 = mare.exec.run(ctx, function() return pcall(get) end)
            local ok3, r3 = pcall(function()
                return mare.http.request({ url = "http://localhost:9/redirect", proxy = REDIRECT_PROXY }):text()
            end)
            return tostring(ok1) .. ":" .. tostring(r1) .. " " .. tostring(ok2) .. ":" .. tostring(r2)
                .. " " .. tostring(ok3) .. ":" .. tostring(r3)"#,
        )
        .await;
        assert_eq!(got, "true:ok true:ok true:ok");
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(redirected.lock().unwrap().len(), 2, "the hop goes through the explicit proxy too");
        h.shutdown().await;
    })
    .await
}

/// #1199: a redirect reqwest follows itself is judged again. The `http://` request takes the HTTP
/// `HTTP_PROXY`, but its hop to `https://` would take the SOCKS `ALL_PROXY`.
#[tokio::test]
async fn a_redirect_hop_that_would_use_a_socks_env_proxy_is_refused() {
    local(async {
        let mut env = TestEnv::new().await;
        let (proxy_port, seen) = http_server("https://127.0.0.1:1/x".into());
        env.set_var("HTTP_PROXY", format!("http://127.0.0.1:{proxy_port}"));
        // hyper-util drops `socks://`, so without the hop check the https hop would go direct
        env.set_var("ALL_PROXY", "socks://127.0.0.1:1");
        env.set_var("NO_PROXY", "");
        let h = env.host().no_session().build().await;
        let got: String = eval(
            &h,
            r#"local ok, r = pcall(function() return mare.http.request({ url = "http://localhost:9/redirect" }):text() end)
            return tostring(ok) .. ":" .. tostring(r)"#,
        )
        .await;
        assert!(got.starts_with("false:") && got.contains("ALL_PROXY=socks://127.0.0.1:1: SOCKS proxies"), "{got}");
        assert_eq!(seen.lock().unwrap().len(), 1, "only the first request reaches the HTTP proxy");
        h.shutdown().await;
    })
    .await
}
