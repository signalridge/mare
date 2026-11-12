//! Third-party wires (SPEC §5.1, SPLIT3 N2): a wire a user plugin registers with a `describe`
//! makes its params route known (an init.lua rule maps it and the wire applies it), shows in the
//! opencode Go doctor line at its own path, and is blamed on the plugin declaring it
//! (`wires = { … }`) while that plugin is turned off. Nothing here names a built-in wire.

use super::*;

/// A wire that answers with what it was handed: the endpoint's url and auth, and the `level`
/// field its params route mapped into the body.
const ECHO_WIRE: &str = r#"return {
  name = "echo-wire", inject = { "llm" }, wires = { "echo-chat" },
  apply = function(ctx)
    ctx.llm:register_wire("echo-chat", function(e, req, sink)
      local w = { body = {}, headers = {} }
      ctx.llm:apply_params(req, w)
      local text = e.url .. " " .. tostring(e.auth) .. " " .. tostring(w.body.level)
      sink({ type = "text_delta", delta = text })
      return { role = "assistant", content = { { type = "text", text = text } }, stop_reason = "stop",
        usage = { input = 1, output = 1, cache_read = 0, cache_write = 0 } }
    end, { route = "echo", path = "/echo/send", auth = { "bearer" } })
  end,
}"#;

async fn wire_host(env: &mut TestEnv, server: &MockServer, extra: Value) -> Arc<Host> {
    env.set_var("OPENCODE_API_KEY", "test-opencode");
    let dir = env.config_dir().join("plugins");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("echo-wire.lua"), ECHO_WIRE).unwrap();
    let base = &server.base;
    let h = env
        .host()
        .config(json!({ "plugins": {
            "llm": { "retries": 0 },
            "provider-opencode-go": {
                "base_url": format!("{base}/gw"),
                "routes": { "echo": { "path": "/x", "wire": "echo-chat" } },
                "model_routes": { "crouton-*": "echo" },
            },
        } }))
        .config(extra)
        .user_plugins()
        .no_session()
        .build()
        .await;
    global(&h, "LLM", h.service_table("llm").unwrap());
    expose(&h);
    h
}

/// The opencode Go doctor line.
async fn doctor_routes(h: &Host) -> String {
    eval(
        h,
        r#"local checks = {} C:emit("doctor", checks)
           for _, c in ipairs(checks) do if c.name == "opencode Go routes" then return c.detail end end"#,
    )
    .await
}

#[tokio::test]
async fn a_third_party_wire_gets_params_mappings_and_shows_in_doctor() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = wire_host(&mut env, &server, json!({})).await;
        exec(&h, r#"mare.config.param_rules = { { route = "echo", define = { effort = { wire = { echo = { level = "$value" } } } } } }"#)
            .await;
        let probs: String = eval(&h, r#"return table.concat(LLM:explain_params(nil, "opencode-go/crouton-alpha-free").problems, ";")"#).await;
        assert!(!probs.contains("unknown route"), "the wire's describe makes route echo known: {probs}");
        let text: String = eval(
            &h,
            r#"local r = LLM:stream(nil, { model = LLM:resolve(nil, "opencode-go/crouton-alpha-free"), system = "S",
                 no_fallback = true, messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)
               return r.content[1].text"#,
        )
        .await;
        assert_eq!(text, format!("{}/gw/x/echo/send bearer medium", server.base), "url from describe.path, effort mapped");
        let detail = doctor_routes(&h).await;
        assert!(detail.contains(&format!("echo → {}/gw/x/echo/send (echo-chat)", server.base)), "{detail}");
        // a route nothing provides is still named (and listed against the known ones)
        exec(&h, r#"mare.config.param_rules = { { route = "telnet", define = {} } }"#).await;
        let probs: String = eval(&h, r#"return table.concat(LLM:explain_params(nil, "openai/gpt-6.1-terra").problems, ";")"#).await;
        assert!(probs.contains("unknown route \"telnet\"") && probs.contains("echo"), "{probs}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_turned_off_wire_plugin_is_blamed_by_its_declaration() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = wire_host(&mut env, &server, json!({ "plugins": { "echo-wire": { "enabled": false } } })).await;
        let (owner, wires): (String, String) = eval(
            &h,
            r#"return LLM:wire_owner(nil, "echo-chat"), table.concat(mare.plugins.status("echo-wire").wires, ",")"#,
        )
        .await;
        assert_eq!((owner.as_str(), wires.as_str()), ("echo-wire", "echo-chat"));
        let why: String = eval(
            &h,
            r#"return LLM:provider(nil, "opencode-go").unavailable_for(LLM:resolve(nil, "opencode-go/crouton-alpha-free"))"#,
        )
        .await;
        assert_eq!(why, "provider opencode-go route echo unavailable (plugin echo-wire is disabled)");
        let err: String = eval(&h, r#"local m = LLM:resolve(nil, "opencode-go/crouton-alpha-free")
          local msg = LLM:stream(nil, { model = m, messages = {}, no_fallback = true }, function() end)
          return msg.error"#).await;
        assert!(err.contains("echo-chat") && err.contains("wire"), "missing wire must refuse the request: {err}");
        let detail = doctor_routes(&h).await;
        assert!(detail.contains(&format!("echo → {}/gw/x (echo-chat, unavailable)", server.base)), "{detail}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn gateway_alias_uses_the_wires_route_for_selection_and_mapping() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = wire_host(
            &mut env,
            &server,
            json!({ "plugins": { "provider-opencode-go": {
            "routes": { "alias": { "path": "/alias", "wire": "echo-chat" } },
            "model_routes": { "crouton-*": "alias" },
        } } }),
        )
        .await;
        exec(
            &h,
            r#"mare.config.param_rules = { { route = "echo", define = { effort = {
          default = "high", wire = { echo = { level = "$value" } }
        } } } }"#,
        )
        .await;
        let (route, wire_route, value): (String, String, String) = eval(
            &h,
            r#"
          local m = LLM:resolve(nil, "opencode-go/crouton-alpha-free")
          local gateway, _, wire = LLM:route_of(nil, m)
          return gateway, wire, LLM:resolve_params(nil, m).params.effort
        "#,
        )
        .await;
        assert_eq!((route.as_str(), wire_route.as_str(), value.as_str()), ("alias", "echo", "high"));
        let lines: String =
            eval(&h, r#"return table.concat(LLM:explain_lines(nil, "opencode-go/crouton-alpha-free"), "\n")"#).await;
        assert!(lines.contains("route alias → echo"), "preview shows both routes: {lines}");
        let text: String = eval(
            &h,
            r#"local m = LLM:resolve(nil, "opencode-go/crouton-alpha-free")
          local msg = LLM:stream(nil, { model = m, messages = {}, no_fallback = true }, function() end)
          return msg.content[1].text"#,
        )
        .await;
        assert_eq!(text, format!("{}/gw/alias/echo/send bearer high", server.base));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn gateway_auth_is_checked_against_the_selected_wire() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = wire_host(
            &mut env,
            &server,
            json!({ "plugins": { "provider-opencode-go": {
          "routes": { "echo": { "auth": "x-api-key" } },
        } } }),
        )
        .await;
        let (why, stop, err): (String, String, String) = eval(
            &h,
            r#"
          local m = LLM:resolve(nil, "opencode-go/crouton-alpha-free")
          local why = LLM:provider(nil, "opencode-go").unavailable_for(m)
          local msg = LLM:stream(nil, { model = m, messages = {}, no_fallback = true }, function() end)
          return tostring(why), msg.stop_reason, tostring(msg.error)
        "#,
        )
        .await;
        assert!(why.contains("x-api-key") && why.contains("echo-chat"), "{why}");
        assert_eq!(stop, "error");
        assert!(err.contains("x-api-key") && err.contains("echo-chat"), "{err}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn gateway_defaults_to_the_selected_wires_first_auth_style() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = wire_host(&mut env, &server, json!({})).await;
        let text: String = eval(
            &h,
            r#"
          local stream = LLM:wire(nil, "echo-chat")
          LLM:register_wire(nil, "echo-alt", stream,
            { route = "echo", path = "/echo/send", auth = { "x-api-key", "bearer" } })
          LLM:provider(nil, "opencode-go").routes.echo.wire = "echo-alt"
          local m = LLM:resolve(nil, "opencode-go/crouton-alpha-free")
          local msg = LLM:stream(nil, { model = m, messages = {}, no_fallback = true }, function() end)
          return msg.content[1].text
        "#,
        )
        .await;
        assert_eq!(text, format!("{}/gw/x/echo/send x-api-key nil", server.base));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn an_inflight_request_uses_the_wire_that_selected_its_parameters() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = wire_host(&mut env, &server, json!({})).await;
        let text: String = eval(&h, r#"
          mare.config.param_rules = { { route = "echo", define = { effort = { wire = { echo = { level = "$value" } } } } } }
          LLM:register_wire(nil, "echo-alt", function()
            return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "wrong wire" } } }
          end, { route = "other", path = "/other", auth = { "bearer" } })
          local p = LLM:provider(nil, "opencode-go")
          local original = p.stream
          p.stream = function(req, sink)
            p.routes.echo.wire = "echo-alt" -- change the registry after llm resolved the request
            return original(req, sink)
          end
          local m = LLM:resolve(nil, "opencode-go/crouton-alpha-free")
          local msg = LLM:stream(nil, { model = m, messages = {}, no_fallback = true }, function() end)
          return msg.content[1].text
        "#).await;
        assert_eq!(text, format!("{}/gw/x/echo/send bearer medium", server.base));
        h.shutdown().await;
    }).await
}
