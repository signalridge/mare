//! Third-party wires: a wire a user plugin registers with a `describe`
//! makes its params route known (an init.lua rule maps it and the wire applies it), shows in the
//! opencode Go doctor line at its own path, and is blamed on the plugin declaring it
//! (`wires = { … }`) while that plugin is turned off. Nothing here names a built-in wire.

use super::*;

/// A wire that answers with what it was handed: the endpoint's url and auth, and the `level`
/// field its params route mapped into the body.
const ECHO_WIRE: &str = r#"return {
  name = "echo-wire", inject = { "llm" }, wires = { "echo-chat" },
  apply = function(ctx)
    local function echo_spec(name, route, path, auth)
      return {
        name = name,
        route = route,
        path = path,
        auth = auth,
        encode = function(req, e)
          return { url = e.url, headers = {}, body = {} }, {}
        end,
        finalize = function(_req, e, w)
          w.echo_text = e.url .. " " .. tostring(e.auth) .. " " .. tostring(w.body.level)
        end,
        decoder = function(sink)
          local text = ""
          return {
            event = function(ev)
              text = tostring(ev.data or "")
              sink({ type = "text_delta", delta = text })
              return true
            end,
            finish = function()
              return {
                role = "assistant",
                content = { { type = "text", text = text } },
                stop_reason = "stop",
                usage = { input = 1, output = 1, cache_read = 0, cache_write = 0 },
              }
            end,
          }
        end,
      }
    end
    _G.__KEEP_UNUSED_SPEC = echo_spec
    ctx:on("provider/transport", function(ev)
      if type(ev.request) == "table" and ev.request.echo_text ~= nil then
        local sent = false
        return {
          ok = true,
          status = 200,
          headers = {},
          close = function() end,
          next_event = function()
            if sent then return nil end
            sent = true
            return { data = ev.request.echo_text }
          end,
        }
      end
    end)
    ctx.llm:register_wire(echo_spec("echo-chat", "echo", "/echo/send", { "bearer" }))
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
        .builtins(&["compact", "usage"])
        .config(json!({ "plugins": {
            "llm": { "retries": 0 },
            "provider-opencode-go": {
                "base_url": format!("{base}/gw"),
                "routes": { "echo": { "path": "/x", "wire": "echo-chat" } },
                "model_routes": { "crouton-*": "echo", "mimo-*": "echo" },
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
        r#"local checks = {} C.cordis:get("bus"):emit("kernel/doctor", checks)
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
        exec(&h, r#"mare.config.param_rules = { { rule = { route = "echo", define = { effort = { wire = { echo = { level = "$value" } } } } }, source = { layer = "user" } } }"#)
            .await;
        let probs: String = eval(&h, r#"return table.concat(LLM:explain_params("opencode-go/crouton-alpha-free").problems, ";")"#).await;
        assert!(!probs.contains("unknown route"), "the wire's describe makes route echo known: {probs}");
        let text: String = eval(
            &h,
            r#"local r = LLM:stream({ model = LLM:resolve("opencode-go/crouton-alpha-free"), system = "S",
                 no_fallback = true, messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)
               return r.content[1].text"#,
        )
        .await;
        assert_eq!(text, format!("{}/gw/x/echo/send bearer medium", server.base), "url from describe.path, effort mapped");
        let detail = doctor_routes(&h).await;
        assert!(detail.contains(&format!("echo → {}/gw/x/echo/send (echo-chat)", server.base)), "{detail}");
        // a route nothing provides is still named (and listed against the known ones)
        exec(&h, r#"mare.config.param_rules = { { rule = { route = "telnet", define = {} }, source = { layer = "user" } } }"#).await;
        let probs: String = eval(&h, r#"return table.concat(LLM:explain_params("openai/gpt-6.1-terra").problems, ";")"#).await;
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
            r#"return LLM:wire_owner("echo-chat"), table.concat(mare.plugins.status("echo-wire").wires, ",")"#,
        )
        .await;
        assert_eq!((owner.as_str(), wires.as_str()), ("echo-wire", "echo-chat"));
        let why: String = eval(
            &h,
            r#"return LLM:provider("opencode-go").unavailable_for(LLM:resolve("opencode-go/crouton-alpha-free"))"#,
        )
        .await;
        assert_eq!(why, "provider opencode-go route echo unavailable (plugin echo-wire is disabled)");
        let err: String = eval(
            &h,
            r#"local m = LLM:resolve("opencode-go/crouton-alpha-free")
          local msg = LLM:stream({ model = m, messages = {}, no_fallback = true }, function() end)
          return msg.error"#,
        )
        .await;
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
            r#"mare.config.param_rules = { { rule = { route = "echo", define = { effort = {
          default = "high", wire = { echo = { level = "$value" } }
        } } }, source = { layer = "user" } } }"#,
        )
        .await;
        let (route, wire_route, value): (String, String, String) = eval(
            &h,
            r#"
          local m = LLM:resolve("opencode-go/crouton-alpha-free")
          local gateway, _, wire = LLM:route_of(m)
          return gateway, wire, LLM:resolve_params(m).params.effort
        "#,
        )
        .await;
        assert_eq!((route.as_str(), wire_route.as_str(), value.as_str()), ("alias", "echo", "high"));
        let lines: String =
            eval(&h, r#"return table.concat(LLM:explain_lines("opencode-go/crouton-alpha-free"), "\n")"#).await;
        assert!(lines.contains("route alias → echo"), "preview shows both routes: {lines}");
        let text: String = eval(
            &h,
            r#"local m = LLM:resolve("opencode-go/crouton-alpha-free")
          local msg = LLM:stream({ model = m, messages = {}, no_fallback = true }, function() end)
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
          local m = LLM:resolve("opencode-go/crouton-alpha-free")
          local why = LLM:provider("opencode-go").unavailable_for(m)
          local msg = LLM:stream({ model = m, messages = {}, no_fallback = true }, function() end)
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
          LLM:register_wire({
            name = "echo-alt",
            route = "echo",
            path = "/echo/send",
            auth = { "x-api-key", "bearer" },
            encode = function(_req, e) return { url = e.url, headers = {}, body = {} }, {} end,
            finalize = function(_req, e, w) w.echo_text = e.url .. " " .. tostring(e.auth) .. " " .. tostring(w.body.level) end,
            decoder = function(sink)
              local t = ""
              return {
                event = function(ev) t = tostring(ev.data or ""); sink({ type = "text_delta", delta = t }); return true end,
                finish = function() return { role = "assistant", content = { { type = "text", text = t } }, stop_reason = "stop" } end,
              }
            end,
          })
          LLM:provider("opencode-go").routes.echo.wire = "echo-alt"
          local m = LLM:resolve("opencode-go/crouton-alpha-free")
          local msg = LLM:stream({ model = m, messages = {}, no_fallback = true }, function() end)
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
          mare.config.param_rules = { { rule = { route = "echo", define = { effort = { wire = { echo = { level = "$value" } } } } }, source = { layer = "user" } } }
          LLM:register_wire({
            name = "echo-alt",
            route = "other",
            path = "/other",
            auth = { "bearer" },
            encode = function(req, e) return { url = e.url, headers = {}, body = {} }, {} end,
            finalize = function(_req, _e, w) w.echo_text = "wrong wire" end,
            decoder = function(sink)
              local t = ""
              return {
                event = function(ev) t = tostring(ev.data or ""); sink({ type = "text_delta", delta = t }); return true end,
                finish = function() return { role = "assistant", content = { { type = "text", text = t } }, stop_reason = "stop" } end,
              }
            end,
          })
          local p = LLM:provider("opencode-go")
          local original = p.stream
          p.stream = function(req, sink)
            p.routes.echo.wire = "echo-alt" -- change the registry after llm resolved the request
            return original(req, sink)
          end
          local m = LLM:resolve("opencode-go/crouton-alpha-free")
          local msg = LLM:stream({ model = m, messages = {}, no_fallback = true }, function() end)
          return msg.content[1].text
        "#).await;
        assert_eq!(text, format!("{}/gw/x/echo/send bearer medium", server.base));
        h.shutdown().await;
    }).await
}

/// Drive a wire through the real transport and inspect events and the final message.
#[tokio::test]
async fn a_spec_wire_sends_and_decodes_through_the_shared_path() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/gw/x/send", vec![Resp::sse("data: {\"text\":\"hello\"}\n\ndata: {\"text\":\" world\"}\n\n")]);
        let h = wire_host(&mut env, &server, json!({})).await;
        let result: String = eval(
            &h,
            r#"
          LLM:register_wire({
            name = "spec-chat", route = "echo", path = "/send", auth = { "bearer" },
            encode = function(req, endpoint)
              return { method = "POST", url = endpoint.url, headers = { accept = "text/event-stream" },
                body = { model = req.model.id, input = "hello" } }
            end,
            decoder = function(sink)
              local text = ""
              return {
                event = function(ev)
                  local part = mare.json.decode(ev.data).text
                  text = text .. part
                  sink({ type = "text_delta", delta = part })
                end,
                finish = function()
                  return { role = "assistant", content = { { type = "text", text = text } },
                    stop_reason = "stop", usage = { input = 1, output = 2 } }
                end,
              }
            end,
            error = function(payload) return payload.error end,
          })
          LLM:provider("opencode-go").routes.echo.wire = "spec-chat"
          local seen = {}
          C.cordis:on("provider/request", function(w, ev)
            w.headers["x-wire-hook"] = "yes"
            return ev.next()
          end)
          C.cordis:on("provider/event", function(data, ev)
            seen[#seen + 1] = "raw"
            return ev.next()
          end)
          local msg = LLM:stream({ model = LLM:resolve("opencode-go/crouton-alpha-free"),
            messages = {}, no_fallback = true }, function(ev) seen[#seen + 1] = ev.delta end)
          return (msg.content[1] and msg.content[1].text or tostring(msg.error)) .. "|" .. table.concat(seen, ",")
        "#,
        )
        .await;
        assert_eq!(result, "hello world|raw,hello,raw, world");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].header("authorization"), Some("Bearer test-opencode"));
        assert_eq!(requests[0].header("x-wire-hook"), Some("yes"));
        assert_eq!(requests[0].json()["input"], "hello");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn prepared_overlay_does_not_run_wire_callbacks_during_compaction_measurement() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = wire_host(&mut env, &server, json!({ "models": {
            "opencode-go/mimo-v2.6-flash": { "context_window": 100000, "max_output": 8000 }
        }, "plugins": { "compact": { "threshold_ratio": 1, "headroom_tokens": 0 } } })).await;
        exec(&h, r#"
            BUILDS, APPLIES, MAPS, ENCODES, FINALIZES, WIRES, COMPACT = 0, 0, 0, 0, 0, 0, 0
            LLM:register_wire({ name = "counting-wire", route = "echo", path = "/send", auth = { "bearer" },
                encode = function(req, endpoint)
                    ENCODES = ENCODES + 1
                    return { url = endpoint.url, headers = {}, body = {} }, {}
                end,
                finalize = function(_req, _endpoint, wire)
                    FINALIZES = FINALIZES + 1
                    wire.echo_text = tostring(wire.body.level)
                end,
                decoder = function(sink)
                    local text = ""
                    return { event = function(ev) text = ev.data sink({ type = "text_delta", delta = text }) return true end,
                        finish = function() return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = text } } } end }
                end })
            LLM:provider("opencode-go").routes.echo.wire = "counting-wire"
            mare.config.param_rules = { { rule = { route = "echo", define = { effort = { wire = { echo = function(wire, c)
                MAPS = MAPS + 1
                wire.body.level = c.value
            end } } } }, source = { layer = "user" } } }
            LLM:set_model("opencode-go/mimo-v2.6-flash", { save = false })
            local apply = LLM.apply_params
            LLM.apply_params = function(self, ...) APPLIES = APPLIES + 1 return apply(self, ...) end
            C.cordis:on("request/build", function(req, next)
                BUILDS = BUILDS + 1 req.effort = "high" req.system = string.rep("x", 400000) return next()
            end)
            C.cordis:on("compact/before", function() COMPACT = COMPACT + 1 return true end)
            C.cordis:on("provider/request", function(wire, next) WIRES = WIRES + 1 return next() end)
        "#).await;
        let result = h.prompt("hi", json!({})).await.unwrap();
        assert!(result["error"].is_null(), "{result}");
        assert_eq!(result["text"], "high");
        assert_eq!(eval::<(i64, i64, i64, i64, i64, i64, i64)>(&h,
            "return BUILDS, APPLIES, MAPS, ENCODES, FINALIZES, WIRES, COMPACT").await, (1, 1, 1, 1, 1, 1, 1));
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn spec_wire_dispatches_json_to_body_or_reports_a_malformed_response() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/gw/x/send", vec![Resp::status(200, r#"{"text":"body"}"#)]);
        let h = wire_host(&mut env, &server, json!({})).await;
        let (body, kind): (String, String) = eval(
            &h,
            r#"
          local with_body = true
          LLM:register_wire({
            name = "json-chat", route = "echo", path = "/send", auth = { "bearer" },
            encode = function(req, endpoint)
              return { method = "POST", url = endpoint.url, headers = {}, body = { model = req.model.id } }
            end,
            decoder = function()
              local text
              return {
                event = function() error("JSON must not be fed as an SSE event") end,
                body = with_body and function(raw) text = mare.json.decode(raw).text end or nil,
                finish = function() return { role = "assistant", stop_reason = "stop",
                  content = { { type = "text", text = text } }, usage = { input = 1, output = 1 } } end,
              }
            end,
          })
          LLM:provider("opencode-go").routes.echo.wire = "json-chat"
          local function call()
            return LLM:stream({ model = LLM:resolve("opencode-go/crouton-alpha-free"),
              messages = {}, no_fallback = true }, function() end)
          end
          local ok = call()
          with_body = false
          local bad = call()
          return ok.content[1] and ok.content[1].text or tostring(ok.error), tostring(bad.error_kind)
        "#,
        )
        .await;
        assert_eq!((body.as_str(), kind.as_str()), ("body", "malformed_response"));
        assert_eq!(server.requests().len(), 2);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn spec_wire_extracts_the_http_error_from_its_own_payload_shape() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/gw/x/send",
            vec![Resp::status(400, r#"{"issue":{"code":"bad_input","message":"bad custom input"}}"#)],
        );
        let h = wire_host(&mut env, &server, json!({})).await;
        let (message, kind): (String, String) = eval(
            &h,
            r#"
          LLM:register_wire({
            name = "error-chat", route = "echo", path = "/send", auth = { "bearer" },
            encode = function(req, endpoint)
              return { method = "POST", url = endpoint.url, headers = {}, body = { model = req.model.id } }
            end,
            decoder = function() error("an HTTP error must not start a decoder") end,
            error = function(payload)
              return { api_code = payload.issue.code, message = payload.issue.message }
            end,
          })
          LLM:provider("opencode-go").routes.echo.wire = "error-chat"
          local msg = LLM:stream({ model = LLM:resolve("opencode-go/crouton-alpha-free"),
            messages = {}, no_fallback = true }, function() end)
          return tostring(msg.error), tostring(msg.error_kind)
        "#,
        )
        .await;
        assert!(message.ends_with(": bad custom input"), "{message}");
        assert!(!message.contains("issue") && !message.contains('{'), "{message}");
        assert_eq!(kind, "invalid");
        assert_eq!(server.requests().len(), 1);
        h.shutdown().await;
    })
    .await
}

/// Returning HTTP 200 with a non-SSE Content-Type on a streaming-only wire (Anthropic) fails as
/// non-retryable `malformed_response`.
#[tokio::test]
async fn anthropic_non_sse_200_response_fails_as_non_retryable_malformed_response() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::status(200, r#"{"type":"error","error":{"message":"unexpected"}}"#)]);
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 2 } } })).await;
        let (stop, kind, err): (String, String, String) = eval(
            &h,
            r#"
          local m = LLM:resolve("anthropic/claude-sonnet-5-5")
          local msg = LLM:stream({ model = m, messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            no_fallback = true }, function() end)
          return tostring(msg.stop_reason), tostring(msg.error_kind), tostring(msg.error)
        "#,
        )
        .await;
        assert_eq!((stop.as_str(), kind.as_str()), ("error", "malformed_response"), "{err}");
        assert!(err.contains("unexpected non-streaming response"), "{err}");
        assert_eq!(server.requests().len(), 1, "malformed_response must not be retried");
        h.shutdown().await;
    })
    .await
}

/// A top-level Anthropic HTTP error body without an `error` object must keep the baseline
/// message/type/code parsing (not promote top-level `type`/`code` into API error classification).
#[tokio::test]
async fn anthropic_top_level_error_body_without_error_table_keeps_baseline_classification() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/anthropic",
            vec![Resp::status(
                400,
                r#"{"error":"plain string","type":"rate_limit_error","message":"should stay invalid"}"#,
            )],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 2 } } })).await;
        let (stop, kind, err): (String, String, String) = eval(
            &h,
            r#"
          local m = LLM:resolve("anthropic/claude-sonnet-5-5")
          local msg = LLM:stream({ model = m, messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
            no_fallback = true }, function() end)
          return tostring(msg.stop_reason), tostring(msg.error_kind), tostring(msg.error)
        "#,
        )
        .await;
        assert_eq!((stop.as_str(), kind.as_str()), ("error", "invalid"), "{err}");
        assert!(err.contains("plain string") && !err.contains("should stay invalid"), "{err}");
        assert_eq!(server.requests().len(), 1, "invalid 400 must not be retried as rate_limit");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn register_wire_validates_spec_name_encode_and_decoder() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        global(&h, "LLM", h.service_table("llm").unwrap());
        let errs: String = eval(
            &h,
            r#"
          local function err_of(fn)
            local ok, e = pcall(fn)
            assert(not ok)
            return tostring(e)
          end
          local e1 = err_of(function() LLM:register_wire({ encode = function() end, decoder = function() end }) end)
          local e2 = err_of(function() LLM:register_wire({ name = "bad-1", decoder = function() end }) end)
          local e3 = err_of(function() LLM:register_wire({ name = "bad-2", encode = function() end }) end)
          return e1 .. "|" .. e2 .. "|" .. e3
        "#,
        )
        .await;
        assert!(errs.contains("wire name"), "{errs}");
        assert!(errs.contains("spec.encode"), "{errs}");
        assert!(errs.contains("spec.decoder"), "{errs}");
        h.shutdown().await;
    })
    .await
}

/// Google Generative Language (`google-generate`) registers as a wire spec, generates
/// the model-id URL, decodes plain-JSON 200 responses identically to SSE, classifies stream errors
/// via `spec.errors`, and rejects malformed non-JSON bodies without retrying.
#[tokio::test]
async fn google_wire_generates_model_url_decodes_plain_json_and_matches_sse_events() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        // authored fixture: same chunk sequence as `fixtures/google.sse` returned
        // as a plain-JSON array (Content-Type: application/json).
        let authored_json = serde_json::to_string(&json!([
            {"candidates":[{"content":{"role":"model","parts":[{"text":"Need to read the file.","thought":true}]}}]},
            {"candidates":[{"content":{"role":"model","parts":[{"text":"Reading "}]}}]},
            {"candidates":[{"content":{"role":"model","parts":[{"text":"it now."}]}}]},
            {"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"read","args":{"path":"src/main.rs"}},"thoughtSignature":"c2lnMTIz"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":120,"cachedContentTokenCount":20,"candidatesTokenCount":35,"thoughtsTokenCount":10}}
        ]))
        .unwrap();
        let stream_err_json = serde_json::to_string(&json!({
            "error": { "code": 429, "status": "RESOURCE_EXHAUSTED", "message": "quota hit" }
        }))
        .unwrap();
        server.route(
            "/google",
            vec![
                Resp::status(200, authored_json).header("content-type", "application/json"),
                Resp::sse(fixture("google.sse")),
                Resp::status(200, "not valid json").header("content-type", "text/plain"),
                Resp::status(200, stream_err_json).header("content-type", "application/json"),
            ],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let (owner, route, auth0, prov_wire, same_stream_as_sse, json_usage, bad_kind, bad_err, err_kind, err_msg): (
            String,
            String,
            String,
            String,
            bool,
            String,
            String,
            String,
            String,
            String,
        ) = eval(
            &h,
            r#"
          local owner = assert(LLM:wire_owner("google-generate"))
          local d = assert(LLM:describe_wire("google-generate"))
          local p = assert(LLM:provider("google"))
          local m = assert(LLM:resolve("google/gemini-2.5-pro"))
          local req = { model = m, system = "S", no_fallback = true,
            messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }

          local ev_json, ev_sse = {}, {}
          local m_json = LLM:stream(req, function(ev) ev_json[#ev_json + 1] = ev end)
          local m_sse = LLM:stream(req, function(ev) ev_sse[#ev_sse + 1] = ev end)
          local events_match = #ev_json == #ev_sse
          for i = 1, #ev_json do
            if ev_json[i].type ~= ev_sse[i].type or ev_json[i].delta ~= ev_sse[i].delta or ev_json[i].name ~= ev_sse[i].name then
              events_match = false
            end
          end
          local same = events_match
            and m_json.stop_reason == m_sse.stop_reason
            and m_json.content[1].text == m_sse.content[1].text
            and m_json.content[2].text == m_sse.content[2].text
            and m_json.content[3].name == m_sse.content[3].name
            and m_json.usage.input == m_sse.usage.input
            and m_json.usage.output == m_sse.usage.output
            and m_json.usage.cache_read == m_sse.usage.cache_read
            and m_json.usage.reasoning == m_sse.usage.reasoning

          local m_bad = LLM:stream(req, function() end)
          local m_err = LLM:stream(req, function() end)
          return owner, d.route, d.auth[1], tostring(p.wire), same, mare.json.encode(m_json.usage),
            tostring(m_bad.error_kind), tostring(m_bad.error),
            tostring(m_err.error_kind), tostring(m_err.error)
        "#,
        )
        .await;

        assert_eq!(owner, "provider-google");
        assert_eq!(route, "google");
        assert_eq!(auth0, "x-goog-api-key");
        assert_eq!(prov_wire, "google-generate");
        assert!(same_stream_as_sse, "plain-JSON 200 must decode to identical events/message as SSE: {json_usage}");
        assert_eq!((bad_kind.as_str(), bad_err.contains("neither SSE nor JSON")), ("malformed_response", true), "{bad_err}");
        assert_eq!(err_kind, "rate_limit", "{err_msg}");
        assert!(err_msg.contains("quota hit"), "{err_msg}");

        let reqs = server.requests();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[0].path, "/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse");
        assert_eq!(reqs[0].header("x-goog-api-key"), Some("test-google"));
        h.shutdown().await;
    })
    .await
}

/// The Responses wire registers as a spec and sends via a gateway.
#[tokio::test]
async fn responses_wire_registers_spec_and_sends_via_gateway() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/gw/openai/v1/responses", vec![Resp::sse(responses_text("old wire"))]);
        let h = wire_host(&mut env, &server, json!({})).await;
        let (text, route, path): (String, String, String) = eval(
            &h,
            r#"
          local p = LLM:provider("opencode-go")
          p.model_routes = {}
          local d = LLM:describe_wire("openai-responses")
          local msg = LLM:stream({ model = LLM:resolve("opencode-go/crouton-alpha-free"),
            messages = {}, no_fallback = true }, function() end)
          return msg.content[1] and msg.content[1].text or tostring(msg.error), d.route, d.path
        "#,
        )
        .await;
        assert_eq!((text.as_str(), route.as_str(), path.as_str()), ("old wire", "responses", "/responses"));
        assert_eq!(server.requests().len(), 1);
        assert_eq!(server.requests()[0].header("authorization"), Some("Bearer test-opencode"));
        h.shutdown().await;
    })
    .await
}

/// Parser state is reachable through each wire module's `new_parser`. Exercise raw table operations
/// while a stream is active, including the effect of a caller replacing an accumulated field.
#[tokio::test]
async fn parser_state_is_opaque_during_streaming() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let checks: String = eval(
            &h,
            r#"
local ANTHROPIC = require("provider-anthropic.wire")
local RESPONSES = require("provider-openai.wire")
local COMPAT = require("provider-openai-compat.wire")
local GOOGLE = require("provider-google.wire")
local function feed(p, d) p.feed({data = mare.json.encode(d)}) end
local function check(t, key, after)
  local found = false
  for k in next, t do if k == key then found = true end end
  assert(rawget(t, key) == nil and not found and t[key] == "a")
  t[key] = "replaced"
  after()
  assert(t[key] == "replacedz")
  t[key] = nil
  assert(not pcall(after))
  t[key] = "backing"
  rawset(t, key, "shadow")
  assert(rawget(t, key) == "shadow")
  rawset(t, key, nil)
  assert(t[key] == "backing")
  after()
  return t[key]
end
local a = ANTHROPIC.new_parser(function() end)
feed(a, {type="content_block_start", index=0, content_block={type="text", text=""}})
feed(a, {type="content_block_delta", index=0, delta={type="text_delta", text="a"}})
local ar = check(a.blocks[1], "text", function()
  feed(a, {type="content_block_delta", index=0, delta={type="text_delta", text="z"}})
end)
local r = RESPONSES.new_parser(function() end)
feed(r, {type="response.output_item.added", item={type="function_call", id="item", call_id="call", name="f"}})
feed(r, {type="response.function_call_arguments.delta", item_id="item", delta="a"})
local rr = check(r.tools.item, "args", function()
  feed(r, {type="response.function_call_arguments.delta", item_id="item", delta="z"})
end)
local c = COMPAT.new_parser(function() end)
feed(c, {choices={{delta={content="a"}}}})
local cr = check(c, "text", function() feed(c, {choices={{delta={content="z"}}}}) end)
local g = GOOGLE.new_parser(function() end)
feed(g, {candidates={{content={parts={{text="a"}}}}}})
local gr = check(g.content[1], "text", function()
  feed(g, {candidates={{content={parts={{text="z"}}}}}})
end)
return table.concat({ar, rr, cr, gr}, "|")
"#,
        )
        .await;
        assert_eq!(checks, "backingz|backingz|backingz|backingz");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn buffered_provider_parsers_preserve_events_and_final_messages() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let result: bool = eval(&h, r#"
local ANTHROPIC = require("provider-anthropic.wire")
local RESPONSES = require("provider-openai.wire")
local COMPAT = require("provider-openai-compat.wire")
local GOOGLE = require("provider-google.wire")
local function feed(p, d) p.feed({data = mare.json.encode(d)}) end
local function sink(events) return function(e) events[#events+1] = e end end
local function check(events, expected)
  assert(mare.json.encode(events) == mare.json.encode(expected))
end
local aev = {}
local a = ANTHROPIC.new_parser(sink(aev))
feed(a, {type="content_block_start", index=0, content_block={type="thinking", thinking="start", signature="s"}})
feed(a, {type="content_block_delta", index=0, delta={type="thinking_delta", thinking="é"}})
feed(a, {type="content_block_delta", index=0, delta={type="signature_delta", signature="ig"}})
feed(a, {type="content_block_start", index=1, content_block={type="tool_use", id="id", name="f", input={}}})
feed(a, {type="content_block_delta", index=1, delta={type="input_json_delta", partial_json='{"x":'}})
feed(a, {type="content_block_delta", index=1, delta={type="input_json_delta", partial_json='"yes"}'}})
feed(a, {type="content_block_stop", index=1})
feed(a, {type="message_delta", delta={stop_reason="tool_use"}, usage={output_tokens=3}})
feed(a, {type="message_stop"})
local am = a.finish()
assert(am.content[1].type == "reasoning" and am.content[1].text == "starté" and am.content[1].native["anthropic-messages"].signature == "sig")
assert(am.content[2].arguments.x == "yes" and am.content[2].json == nil and am.stop_reason == "tool_use" and am.usage.output == 3)
assert(mare.json.decode(mare.json.encode(am)).content[1].text == "starté")
check(aev, {{type="reasoning_delta", delta="é"}, {type="tool_call_start", tool_call_id="id", name="f"},
 {type="tool_call_delta", tool_call_id="id", delta='{"x":'}, {type="tool_call_delta", tool_call_id="id", delta='"yes"}'}})
local rev = {}
local r = RESPONSES.new_parser(sink(rev))
feed(r, {type="response.output_item.added", item={type="function_call", id="item", call_id="id", name="f"}})
feed(r, {type="response.function_call_arguments.delta", item_id="item", delta='{"x":'})
feed(r, {type="response.function_call_arguments.delta", item_id="item", delta='"yes"}'})
feed(r, {type="response.output_item.done", item={type="function_call", call_id="id", name="f", arguments='{"x":"yes"}'}})
feed(r, {type="response.completed", response={usage={input_tokens=2, output_tokens=3}}})
local rm = r.finish()
assert(rm.content[1].arguments.x == "yes" and rm.stop_reason == "tool_use" and rm.usage.output == 3)
check(rev, {{type="tool_call_start", tool_call_id="id", name="f"}, {type="tool_call_delta", tool_call_id="id", delta='{"x":'}, {type="tool_call_delta", tool_call_id="id", delta='"yes"}'}})
-- A synchronous sink can observe and reenter the current parser after an append.
local observed, nested, reentrant = {}, false, nil
reentrant = COMPAT.new_parser(function(e)
  observed[#observed + 1] = reentrant.text
  if not nested then
    nested = true
    feed(reentrant, {choices={{delta={content="nested"}}}})
  end
end)
feed(reentrant, {choices={{delta={content="first"}, finish_reason="stop"}}})
assert(observed[1] == "first" and observed[2] == "firstnested")
assert(reentrant.finish_message().content[1].text == "firstnested")
local cev = {}
local c = COMPAT.new_parser(sink(cev))
feed(c, {choices={{delta={content="a", reasoning_content="é", tool_calls={{index=0, id="id", ["function"]={arguments='{"x":'}}}}}}})
feed(c, {choices={{delta={content="b", tool_calls={{index=0, ["function"]={name="f", arguments='"yes"}'}}}}, finish_reason="tool_calls"}}})
local cm = c.finish_message()
assert(cm.content[1].type == "reasoning" and cm.content[1].text == "é" and cm.content[2].text == "ab" and cm.content[3].arguments.x == "yes" and cm.stop_reason == "tool_use")
check(cev, {{type="reasoning_delta", delta="é"}, {type="text_delta", delta="a"}, {type="text_delta", delta="b"},
 {type="tool_call_start", tool_call_id="id", name="f"}, {type="tool_call_delta", tool_call_id="id", delta='{"x":'}, {type="tool_call_delta", tool_call_id="id", delta='"yes"}'}})
local gev = {}
local g = GOOGLE.new_parser(sink(gev))
feed(g, {candidates={{content={parts={{text="a"}, {text="é"}, {thought=true, text="think", thoughtSignature="sig"}, {functionCall={id="id", name="f", args={x="yes"}}}}}, finishReason="STOP"}}, usageMetadata={candidatesTokenCount=3}})
local gm = g.finish_message()
assert(gm.content[1].text == "aé" and gm.content[2].type == "reasoning" and gm.content[2].text == "think" and gm.content[2].native["google-generate"].thought_signature == "sig")
assert(gm.content[3].arguments.x == "yes" and gm.stop_reason == "tool_use" and gm.usage.output == 3)
assert(mare.json.decode(mare.json.encode(gm)).content[1].text == "aé")
check(gev, {{type="text_delta", delta="a"}, {type="text_delta", delta="é"}, {type="reasoning_delta", delta="think"}, {type="tool_call_start", tool_call_id="id", name="f"}})
return true
"#).await;
        assert!(result);
        h.shutdown().await;
    }).await
}

/// `openai-responses` registers via the wire spec (`encode`, `decoder`, `errors`, `finalize`),
/// supports `on_unauthorized` HTTP 401 credential refresh + re-encode + single retry.
#[tokio::test]
async fn responses_wire_uses_responses_spec_and_on_unauthorized_refresh() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/openai/responses",
            vec![
                Resp::status(401, r#"{"error":{"message":"expired token","code":"invalid_api_key"}}"#),
                Resp::sse(responses_text("refreshed ok")),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "plugins": {
                    "llm": { "retries": 0 },
                    "provider-openai": { "base_url": format!("{}/openai", server.base), "transport": "http" }
                }
            }),
        )
        .await;
        expose(&h);
        let (has_spec_fields, text, req_hook_count): (bool, String, i64) = eval(
            &h,
            r#"
local _, owner = LLM:wire("openai-responses")
local desc = assert(LLM:describe_wire("openai-responses"))
local has_spec = (owner == "provider-openai") and desc.route == "responses" and desc.path == "/responses"

local hook_count = 0
C.cordis:on("provider/request", function(w, next)
  hook_count = hook_count + 1
  return next(w)
end)

local key_val = "stale-key"
local p = assert(LLM:provider("openai"))
local orig_stream = p.stream
local ep_calls = 0
local refreshed = false
LLM:register_provider({
  provider = "unauth-resp",
  replace = true,
  route = "responses",
  is_configured = function() return true end,
  models = { { model_id = "gpt-test", name = "Test" } },
  on_unauthorized = function()
    if refreshed then return false end
    refreshed = true
    key_val = "fresh-key"
    return true
  end,
  stream = function(req, sink)
    return LLM:wire("openai-responses")(function()
      ep_calls = ep_calls + 1
      return {
        provider = "unauth-resp",
        label = "UnauthResp",
        url = p.endpoint and nil or (mare.config.plugins["provider-openai"].base_url .. "/responses"),
        key = key_val,
        auth = "bearer",
        transport = "http",
        on_unauthorized = function()
          if refreshed then return false end
          refreshed = true
          key_val = "fresh-key"
          return true
        end,
      }
    end, req, sink)
  end,
})
local msg = LLM:stream({ model = LLM:resolve("unauth-resp/gpt-test"), messages = {
  { role = "user", content = { { type = "text", text = "hi" } } }
}, no_fallback = true }, function() end)
return has_spec, (msg.content[1] and msg.content[1].text or tostring(msg.error)), hook_count
"#,
        )
        .await;
        assert!(has_spec_fields, "openai-responses must register as S5 spec");
        assert_eq!(text, "refreshed ok");
        assert_eq!(req_hook_count, 2, "401 + on_unauthorized retry must re-encode and fire provider/request twice");
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].header("authorization"), Some("Bearer stale-key"));
        assert_eq!(reqs[1].header("authorization"), Some("Bearer fresh-key"));
        h.shutdown().await;
    })
    .await
}

/// The temporary 3-arg `register_wire(name, fn, describe)` adapter is removed, and
/// `provider-openai-compat` registers `openai-chat` as a wire spec usable over gateways.
#[tokio::test]
async fn rejects_three_arg_register_wire_and_registers_openai_chat_spec() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/gw/openai/v1/chat/completions",
            vec![Resp::sse(compat_events(&[compat_text("gateway chat ok"), compat_stop()]))],
        );
        let h = wire_host(
            &mut env,
            &server,
            json!({
                "plugins": {
                    "provider-opencode-go": {
                        "routes": { "chat": { "path": "/openai/v1", "wire": "openai-chat" } }
                    }
                }
            }),
        )
        .await;
        let (rejected_three_arg, chat_owner, gw_text): (bool, String, String) = eval(
            &h,
            r#"
local ok3 = pcall(LLM.register_wire, LLM, "legacy-three", function() end, { route = "chat" })
local _, owner = LLM:wire("openai-chat")
local p = LLM:provider("opencode-go")
p.model_routes = { ["*"] = "chat" }
local msg = LLM:stream({ model = LLM:resolve("opencode-go/crouton-alpha-free"),
  messages = { { role = "user", content = { { type = "text", text = "hi" } } } }, no_fallback = true }, function() end)
return (not ok3), tostring(owner), (msg.content[1] and msg.content[1].text or tostring(msg.error))
"#,
        )
        .await;
        assert!(rejected_three_arg, "3-argument register_wire must be rejected once S9 lands");
        assert_eq!(chat_owner, "provider-openai-compat");
        assert_eq!(gw_text, "gateway chat ok");
        assert_eq!(server.count("/gw/openai/v1/chat/completions"), 1);
        h.shutdown().await;
    })
    .await
}

/// Across all 4 built-in wires (`openai-responses`, `openai-chat`, `anthropic-messages`,
/// `google-generate`), `provider/request` fire count equals actual mock HTTP requests (normal + retry + 401 refresh).
#[tokio::test]
async fn provider_request_count_matches_mock_requests_across_all_four_wires() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let cmd_key_file = env.cwd.join("v8-cmd-key.txt");
        std::fs::write(&cmd_key_file, "cmd-key-1").unwrap();
        let cmd_script = format!("printf 'cmd-key-2' > '{}'; cat '{}'", cmd_key_file.display(), cmd_key_file.display());

        server.route(
            "/openai/responses",
            vec![
                Resp::status(500, r#"{"error":{"message":"transient"}}"#),
                Resp::sse(responses_text("resp-ok")),
            ],
        );
        server.route(
            "/compat/chat/completions",
            vec![
                Resp::status(401, r#"{"error":{"message":"rotated"}}"#),
                Resp::sse(compat_events(&[compat_text("chat-ok"), compat_stop()])),
            ],
        );
        server.route(
            "/anthropic/v1/messages",
            vec![
                Resp::status(500, r#"{"error":{"type":"api_error","message":"boom"}}"#),
                Resp::sse(fixture("anthropic-text.sse")),
            ],
        );
        server.route(
            "/google",
            vec![Resp::sse(fixture("google.sse"))],
        );

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": {
                    "compat": {
                        "base_url": format!("{}/compat", server.base),
                        "api_key": { "cmd": ["sh", "-c", cmd_script], "refresh_interval_ms": 600000 }
                    }
                },
                "plugins": {
                    "llm": { "retries": 2, "retry_base_ms": 1, "retry_max_ms": 5 },
                    "provider-openai": { "base_url": format!("{}/openai", server.base), "transport": "http" },
                    "provider-anthropic": { "base_url": format!("{}/anthropic", server.base) },
                    "provider-google": { "base_url": format!("{}/google", server.base) }
                }
            }),
        )
        .await;
        expose(&h);
        let counts: String = eval(
            &h,
            r#"
local counts = {}
C.cordis:on("provider/request", function(w, next)
  counts[w.provider] = (counts[w.provider] or 0) + 1
  return next(w)
end)
local msgs = { { role = "user", content = { { type = "text", text = "hi" } } } }
local r1 = LLM:stream({ model = LLM:resolve("openai/gpt-6.1-terra"), messages = msgs, no_fallback = true }, function() end)
local r2 = LLM:stream({ model = LLM:resolve("compat/chat-model"), messages = msgs, no_fallback = true }, function() end)
local r3 = LLM:stream({ model = LLM:resolve("anthropic/claude-opus-5-5"), messages = msgs, no_fallback = true }, function() end)
local r4 = LLM:stream({ model = LLM:resolve("google/gemini-2.5-pro"), messages = msgs, no_fallback = true }, function() end)
assert(r1.stop_reason ~= "error" and r2.stop_reason ~= "error" and r3.stop_reason ~= "error" and r4.stop_reason ~= "error")
return string.format("%d,%d,%d,%d", counts.openai or 0, counts.compat or 0, counts.anthropic or 0, counts.google or 0)
"#,
        )
        .await;
        assert_eq!(counts, "2,2,2,1", "provider/request count must equal mock requests on every wire");
        assert_eq!(server.count("/openai/responses"), 2);
        assert_eq!(server.count("/compat/chat/completions"), 2);
        assert_eq!(server.count("/anthropic/v1/messages"), 2);
        assert_eq!(server.count("/google"), 1);
        h.shutdown().await;
    })
    .await
}

/// Wire plugins declare token estimation hints (`estimate_hints`) in `llm:register_wire(spec)`:
/// built-in wires cap Anthropic `media_type`, Gemini `mimeType`, OpenAI `input_image` and
/// `encrypted_content`, custom wires register and dispose cleanly on unload, and malformed
/// `estimate_hints` are rejected by validation.
#[tokio::test]
async fn wire_estimate_hints_register_with_wire_and_dispose_on_unload() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = wire_host(&mut env, &server, json!({})).await;
        let (anthropic_tok, gemini_tok, enc_tok, custom_before, custom_after, custom_unloaded, bad_unknown, bad_cap): (
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            bool,
            bool,
        ) = eval(
            &h,
            r#"
            local blob = string.rep("A", 50000)
            local anthropic = { type = "image", source = { type = "base64", media_type = "image/png", data = blob } }
            local gemini = { inlineData = { mimeType = "image/png", data = blob } }
            local enc = { { type = "compaction", encrypted_content = blob } }
            local custom = { { custom_mime = "image/webp", data = blob }, { custom_opaque = blob } }
            local before = mare.text.tokens(custom)
            local fiber = C.cordis:use({
                name = "custom-hint-plugin",
                inject = { "llm" },
                apply = function(ctx)
                    ctx.llm:register_wire({
                        name = "custom-hint-wire",
                        route = "custom-hint",
                        path = "/custom",
                        auth = { "bearer" },
                        encode = function() return { method = "POST", url = "", headers = {}, body = {} } end,
                        decoder = function() return { event = function() end, finish = function() return { role = "assistant", content = {} } end } end,
                        estimate_hints = {
                            image_mime_keys = { "custom_mime" },
                            capped_fields = { custom_opaque = 1024 },
                        },
                    })
                end,
            })
            fiber:await():await()
            local after = mare.text.tokens(custom)
            fiber:dispose():await()
            local unloaded = mare.text.tokens(custom)

            local base_spec = {
                name = "bad-hint-wire",
                route = "bad-hint",
                path = "/bad",
                auth = { "bearer" },
                encode = function() return { method = "POST", url = "", headers = {}, body = {} } end,
                decoder = function() return { event = function() end, finish = function() return { role = "assistant", content = {} } end } end,
            }
            local s1 = table.copy(base_spec)
            s1.estimate_hints = { unknown_field = { "x" } }
            local ok_unknown = pcall(function() LLM:register_wire(s1) end)
            local s2 = table.copy(base_spec)
            s2.estimate_hints = { capped_fields = { opaque = -5 } }
            local ok_cap = pcall(function() LLM:register_wire(s2) end)

            return mare.text.tokens(anthropic), mare.text.tokens(gemini), mare.text.tokens(enc), before, after, unloaded, ok_unknown, ok_cap
            "#,
        )
        .await;
        assert!(anthropic_tok < 2500, "built-in anthropic wire must declare media_type hint: {anthropic_tok}");
        assert!(gemini_tok < 2500, "built-in google wire must declare mimeType hint: {gemini_tok}");
        assert!(enc_tok <= 1300, "built-in openai wire must declare encrypted_content hint: {enc_tok}");
        assert!(custom_before > 20000, "unregistered custom wire shape should not be capped: {custom_before}");
        assert!(custom_after < 2000, "registered custom wire estimate_hints must cap custom shapes: {custom_after}");
        assert!(
            custom_unloaded > 20000,
            "disposing custom wire fiber must remove its estimate_hints: {custom_unloaded}"
        );
        assert!(!bad_unknown, "register_wire must reject estimate_hints with unknown fields");
        assert!(!bad_cap, "register_wire must reject estimate_hints with negative capped_fields");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_issue_193_openai_chat_split_function_name_across_streaming_deltas() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("DEEPSEEK_API_KEY", "test-key");
        let server = MockServer::start().await;
        let c0 = json!({
            "id": "chatcmpl-split",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "deepseek-chat",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [
                        {
                            "index": 0,
                            "id": "call_split_1",
                            "type": "function",
                            "function": { "name": "get_", "arguments": "" }
                        },
                        {
                            "index": 1,
                            "id": "call_repeat_2",
                            "type": "function",
                            "function": { "name": "read_file", "arguments": "{\"path\":" }
                        },
                        {
                            "index": 2,
                            "id": "call_prefix_3",
                            "type": "function",
                            "function": { "name": "a", "arguments": "{\"val\":" }
                        }
                    ]
                },
                "finish_reason": Value::Null
            }]
        });
        let c1 = json!({
            "id": "chatcmpl-split",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "deepseek-chat",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [
                        {
                            "index": 0,
                            "function": { "name": "weather", "arguments": "{\"city\":\"Tokyo\"}" }
                        },
                        {
                            "index": 1,
                            "function": { "name": "read_file", "arguments": "\"a.txt\"}" }
                        },
                        {
                            "index": 2,
                            "function": { "name": "append", "arguments": "42}" }
                        }
                    ]
                },
                "finish_reason": Value::Null
            }]
        });
        let c2 = json!({
            "id": "chatcmpl-split",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "deepseek-chat",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
        });
        server.route(
            "/chat/completions",
            vec![Resp::sse(format!("data: {c0}\n\ndata: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n"))],
        );

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "model": "compat/chat-model",
                "fallback_models": [],
                "providers": { "compat": { "base_url": server.base } }
            }),
        )
        .await;
        let out: String = eval(
            &h,
            r#"
            local starts, start_counts, deltas, delta_before_start = {}, {}, {}, {}
            local msg = LLM:stream({
                model = LLM:resolve("compat/chat-model"),
                system = "sys",
                messages = { { role = "user", content = { { type = "text", text = "weather?" } } } },
                tools = {
                    { name = "get_weather", description = "w", parameters = { type = "object" } },
                    { name = "read_file", description = "r", parameters = { type = "object" } },
                    { name = "a", description = "short", parameters = { type = "object" } },
                    { name = "aappend", description = "a", parameters = { type = "object" } },
                },
            }, function(ev)
                if ev.type == "tool_call_start" then
                    starts[ev.tool_call_id] = ev.name
                    start_counts[ev.tool_call_id] = (start_counts[ev.tool_call_id] or 0) + 1
                elseif ev.type == "tool_call_delta" then
                    if not starts[ev.tool_call_id] then
                        delta_before_start[ev.tool_call_id] = true
                    end
                    deltas[ev.tool_call_id] = (deltas[ev.tool_call_id] or "") .. tostring(ev.delta or "")
                end
            end)
            local calls = {}
            for _, b in ipairs(msg.content or {}) do
                if b.type == "tool_call" then
                    calls[b.id] = b
                end
            end
            return mare.json.encode({
                c1 = calls["call_split_1"],
                c2 = calls["call_repeat_2"],
                c3 = calls["call_prefix_3"],
                starts = starts,
                start_counts = start_counts,
                deltas = deltas,
                delta_before_start = delta_before_start,
            })
            "#,
        )
        .await;
        h.shutdown().await;
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["c1"]["arguments"]["city"], "Tokyo", "arguments should be retained: {parsed}");
        assert_eq!(parsed["c1"]["name"], "get_weather", "split function.name deltas should assemble: {parsed}");
        assert_eq!(parsed["c2"]["name"], "read_file", "repeated full name must not concatenate: {parsed}");
        assert_eq!(parsed["c2"]["arguments"]["path"], "a.txt", "repeated-name call arguments retained: {parsed}");
        assert_eq!(
            parsed["c3"]["name"], "aappend",
            "split `a` + `append` must assemble to `aappend`, not be treated as cumulative snapshot: {parsed}"
        );
        assert_eq!(parsed["c3"]["arguments"]["val"], 42, "aappend arguments should be retained: {parsed}");
        assert_eq!(
            parsed["starts"]["call_split_1"], "get_weather",
            "tool_call_start must emit complete assembled name, not truncated first fragment: {parsed}"
        );
        assert_eq!(parsed["starts"]["call_repeat_2"], "read_file", "tool_call_start must emit `read_file`: {parsed}");
        assert_eq!(
            parsed["starts"]["call_prefix_3"], "aappend",
            "tool_call_start must emit `aappend`, not `a` even when `a` is also declared: {parsed}"
        );
        for id in ["call_split_1", "call_repeat_2", "call_prefix_3"] {
            assert_eq!(parsed["start_counts"][id], 1, "{id} must emit tool_call_start exactly once: {parsed}");
            assert!(
                parsed["delta_before_start"][id].is_null(),
                "{id} must not emit tool_call_delta before tool_call_start: {parsed}"
            );
        }
        assert_eq!(
            parsed["deltas"]["call_prefix_3"], "{\"val\":42}",
            "buffered argument deltas must replay after deferred tool_call_start: {parsed}"
        );
        assert_eq!(
            parsed["deltas"]["call_split_1"], "{\"city\":\"Tokyo\"}",
            "tool_call_delta must carry full arguments: {parsed}"
        );
    })
    .await
}

/// Review-fix round 3 (#364) counterexamples:
/// 1) Only `aab` declared, deltas `a`, `a`, `b` on one index -> must assemble `aab` (not `ab`).
/// 2) Both `get` and `get_weather` declared, deltas `get`, args-only, `_weather` -> must defer
///    `tool_call_start` past the args-only delta and emit `get_weather` (not `get`).
#[tokio::test]
async fn openai_chat_split_tool_name_handles_repeated_short_fragments_and_ambiguous_prefix_args_gap() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("DEEPSEEK_API_KEY", "test-key");
        let server = MockServer::start().await;
        let mk = |tcs: Value, finish: Value| {
            json!({
                "id": "chatcmpl-r3",
                "object": "chat.completion.chunk",
                "created": 1700000001,
                "model": "deepseek-chat",
                "choices": [{ "index": 0, "delta": { "tool_calls": tcs }, "finish_reason": finish }]
            })
        };
        let s1 = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            mk(json!([{"index":0,"id":"call_aab","type":"function","function":{"name":"a","arguments":"{\"k\":"}}]), Value::Null),
            mk(json!([{"index":0,"function":{"name":"a","arguments":"\"v\"}"}}]), Value::Null),
            mk(json!([{"index":0,"function":{"name":"b","arguments":""}}]), Value::Null),
            json!({"id":"chatcmpl-r3","object":"chat.completion.chunk","created":1700000001,"model":"deepseek-chat","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        );
        let s2 = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            mk(json!([{"index":0,"id":"call_ambig","type":"function","function":{"name":"get","arguments":""}}]), Value::Null),
            mk(json!([{"index":0,"function":{"arguments":"{\"city\":"}}]), Value::Null),
            mk(json!([{"index":0,"function":{"name":"_weather","arguments":"\"Osaka\"}"}}]), Value::Null),
            json!({"id":"chatcmpl-r3-2","object":"chat.completion.chunk","created":1700000002,"model":"deepseek-chat","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        );
        server.route("/chat/completions", vec![Resp::sse(s1), Resp::sse(s2)]);
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "model": "compat/chat-model",
                "fallback_models": [],
                "providers": { "compat": { "base_url": server.base } }
            }),
        )
        .await;
        let out: String = eval(
            &h,
            r#"
            local function run(tools)
                local starts, deltas, before = {}, {}, {}
                local msg = LLM:stream({
                    model = LLM:resolve("compat/chat-model"),
                    system = "sys",
                    messages = { { role = "user", content = { { type = "text", text = "go" } } } },
                    tools = tools,
                }, function(ev)
                    if ev.type == "tool_call_start" then
                        starts[ev.tool_call_id] = ev.name
                    elseif ev.type == "tool_call_delta" then
                        if not starts[ev.tool_call_id] then before[ev.tool_call_id] = true end
                        deltas[ev.tool_call_id] = (deltas[ev.tool_call_id] or "") .. tostring(ev.delta or "")
                    end
                end)
                local tc
                for _, b in ipairs(msg.content or {}) do
                    if b.type == "tool_call" then tc = b end
                end
                return { tc = tc, starts = starts, deltas = deltas, before = before }
            end
            local r1 = run({ { name = "aab", description = "aab", parameters = { type = "object" } } })
            local r2 = run({
                { name = "get", description = "g", parameters = { type = "object" } },
                { name = "get_weather", description = "gw", parameters = { type = "object" } },
            })
            return mare.json.encode({ r1 = r1, r2 = r2 })
            "#,
        )
        .await;
        h.shutdown().await;
        let p: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(p["r1"]["tc"]["name"], "aab", "a + a + b with only aab declared must assemble aab: {p}");
        assert_eq!(p["r1"]["starts"]["call_aab"], "aab", "tool_call_start must emit aab: {p}");
        assert_eq!(p["r1"]["deltas"]["call_aab"], "{\"k\":\"v\"}", "args must replay cleanly: {p}");
        assert!(p["r1"]["before"]["call_aab"].is_null(), "delta must not precede start: {p}");
        assert_eq!(
            p["r2"]["tc"]["name"], "get_weather",
            "get + args-only + _weather must assemble get_weather: {p}"
        );
        assert_eq!(
            p["r2"]["starts"]["call_ambig"], "get_weather",
            "ambiguous prefix `get` must defer tool_call_start across args-only delta: {p}"
        );
        assert_eq!(p["r2"]["deltas"]["call_ambig"], "{\"city\":\"Osaka\"}", "args must replay: {p}");
        assert!(p["r2"]["before"]["call_ambig"].is_null(), "delta must not precede start: {p}");
    })
    .await
}

/// Review-fix round 4 (#364) counterexamples:
/// - Item ②: Kimi top-level `get` + deferred `get_weather` activated via `system.tools` must reach
///   the decoder so `get` + args-only + `_weather` defers `tool_call_start` and emits `get_weather`.
/// - Item ③: DSML markup-healed tool calls must emit `tool_call_start` and `tool_call_delta`
///   exactly once per recovered call ID (never re-emitted in `finish_message`).
#[tokio::test]
async fn openai_chat_kimi_system_tools_reach_decoder_and_dsml_recovery_emits_once() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("DEEPSEEK_API_KEY", "test-key");
        env.set_var("MOONSHOT_API_KEY", "test-kimi-key");
        let server = MockServer::start().await;
        let mk = |tcs: Value, finish: Value| {
            json!({
                "id": "chatcmpl-r4-kimi",
                "object": "chat.completion.chunk",
                "created": 1700000003,
                "model": "kimi-k2.5",
                "choices": [{ "index": 0, "delta": { "tool_calls": tcs }, "finish_reason": finish }]
            })
        };
        let kimi_sse = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            mk(json!([{"index":0,"id":"call_kimi_1","type":"function","function":{"name":"get","arguments":""}}]), Value::Null),
            mk(json!([{"index":0,"function":{"arguments":"{\"city\":"}}]), Value::Null),
            mk(json!([{"index":0,"function":{"name":"_weather","arguments":"\"Kyoto\"}"}}]), Value::Null),
            json!({"id":"chatcmpl-r4-kimi","object":"chat.completion.chunk","created":1700000003,"model":"kimi-k2.5","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        );
        let dsml_sse = provider_fixture("compat/deepseek-dsml-leak.sse");
        server.route("/kimi/chat/completions", vec![Resp::sse(kimi_sse)]);
        server.route("/deepseek/chat/completions", vec![Resp::sse(&dsml_sse)]);

        let h = provider_host(
            &mut env,
            &server,
            json!({
                "fallback_models": [],
                "providers": {
                    "compat": { "base_url": format!("{}/deepseek", server.base), "dialect": "deepseek" },
                    "kimi": { "base_url": format!("{}/kimi", server.base) }
                }
            }),
        )
        .await;

        let out: String = eval(
            &h,
            r#"
            -- 1. Kimi: `get` eager, `get_weather` deferred & activated by a prior tool_search result.
            local kimi_starts, kimi_deltas = {}, {}
            local kmsg = LLM:stream({
                model = LLM:resolve("kimi/kimi-k3"),
                system = "sys",
                messages = {
                    { role = "user", content = { { type = "text", text = "weather" } } },
                    { role = "assistant", content = { { type = "tool_call", id = "ts_1", name = "tool_search", arguments = { query = "weather" } } } },
                    {
                        role = "tool_result",
                        tool_call_id = "ts_1",
                        tool_name = "tool_search",
                        content = { { type = "text", text = "loaded get_weather" } },
                        details = { loaded_tools = { "get_weather" } },
                    },
                },
                tools = {
                    { name = "tool_search", description = "search", parameters = { type = "object" } },
                    { name = "get", description = "short", parameters = { type = "object" } },
                    { name = "get_weather", description = "gw", parameters = { type = "object" }, defer_loading = true },
                },
            }, function(ev)
                if ev.type == "tool_call_start" then
                    kimi_starts[#kimi_starts + 1] = { id = ev.tool_call_id, name = ev.name }
                elseif ev.type == "tool_call_delta" then
                    kimi_deltas[#kimi_deltas + 1] = { id = ev.tool_call_id, delta = ev.delta }
                end
            end)
            local ktc
            for _, b in ipairs(kmsg.content or {}) do
                if b.type == "tool_call" then ktc = b end
            end

            -- 2. DeepSeek DSML recovery: must emit tool_call_start and tool_call_delta ONCE per id.
            local dsml_starts, dsml_deltas = {}, {}
            local dmsg = LLM:stream({
                model = LLM:resolve("compat/chat-model"),
                system = "sys",
                messages = { { role = "user", content = { { type = "text", text = "read" } } } },
                tools = { { name = "read", description = "r", parameters = { type = "object" } } },
            }, function(ev)
                if ev.type == "tool_call_start" then
                    dsml_starts[#dsml_starts + 1] = { id = ev.tool_call_id, name = ev.name }
                elseif ev.type == "tool_call_delta" then
                    dsml_deltas[#dsml_deltas + 1] = { id = ev.tool_call_id, delta = ev.delta }
                end
            end)
            local dtc
            for _, b in ipairs(dmsg.content or {}) do
                if b.type == "tool_call" then dtc = b end
            end

            return mare.json.encode({
                ktc = ktc,
                kimi_starts = kimi_starts,
                kimi_deltas = kimi_deltas,
                dtc = dtc,
                dsml_starts = dsml_starts,
                dsml_deltas = dsml_deltas,
            })
            "#,
        )
        .await;
        h.shutdown().await;

        let p: Value = serde_json::from_str(&out).unwrap();
        // Verify Kimi request actually sent `get_weather` in system.tools (not top-level tools).
        let kimi_req = server
            .requests()
            .into_iter()
            .find(|r| r.path.contains("/kimi/"))
            .expect("kimi request")
            .json();
        assert!(
            kimi_req["messages"].as_array().unwrap().iter().any(|m| {
                m["role"] == "system"
                    && m["tools"].as_array().is_some_and(|ts| ts.iter().any(|t| t["function"]["name"] == "get_weather"))
            }),
            "fixture must activate get_weather via Kimi system.tools: {kimi_req}"
        );
        assert_eq!(p["ktc"]["name"], "get_weather", "Kimi final tool name must be get_weather: {p}");
        assert_eq!(p["kimi_starts"].as_array().unwrap().len(), 1, "must emit tool_call_start once: {p}");
        assert_eq!(
            p["kimi_starts"][0]["name"], "get_weather",
            "Kimi system.tools-activated get_weather must defer start past `get` + args-only delta: {p}"
        );

        assert_eq!(p["dtc"]["name"], "read", "DSML healed call must recover `read`: {p}");
        assert_eq!(
            p["dsml_starts"].as_array().unwrap().len(),
            1,
            "DSML recovery must emit tool_call_start exactly ONCE for the recovered id, not twice: {p}"
        );
        assert_eq!(
            p["dsml_deltas"].as_array().unwrap().len(),
            1,
            "DSML recovery must emit tool_call_delta exactly ONCE for the recovered id, not twice: {p}"
        );
        assert_eq!(p["dsml_starts"][0]["id"], p["dtc"]["id"], "start id must match final tool_call id: {p}");
    })
    .await
}

/// Issue #188: local tool registration accepts object-root `oneOf`, so the Anthropic Messages
/// encoder must adapt it rather than sending top-level `oneOf` in `input_schema`, while keeping
/// local validation against the original `oneOf` and isolating unadaptable schemas per tool.
#[tokio::test]
async fn anthropic_wire_adapts_object_root_oneof_tool_schema() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        let h = provider_host(&mut env, &server, json!({ "model": "anthropic/claude-sonnet-5-5" })).await;
        expose(&h);
        exec(
            &h,
            r#"T:register("root_oneof_probe", {
                description = "object-root oneOf tool",
                side_effect = "read",
                parameters = {
                    type = "object",
                    oneOf = {
                        { properties = { path = { type = "string" } }, required = { "path" } },
                        { properties = { url = { type = "string" } }, required = { "url" } },
                    },
                },
                execute = function(args) return "ok:" .. tostring(args.path or args.url) end,
            })
            T:register("unadaptable_root_oneof", {
                description = "non-object branch root oneOf tool",
                side_effect = "read",
                parameters = {
                    type = "object",
                    oneOf = {
                        { type = "string" },
                        { type = "object", properties = { a = { type = "string" } } },
                    },
                },
                execute = function() return "no" end,
            })"#,
        )
        .await;
        h.prompt("hello", json!({})).await.unwrap();
        let body = server.requests().pop().unwrap().json();
        let tools = body["tools"].as_array().unwrap();
        let tool = tools
            .iter()
            .find(|t| t["name"] == "root_oneof_probe")
            .expect("root_oneof_probe tool in request");
        assert!(
            tool["input_schema"].get("oneOf").is_none(),
            "Anthropic tool input_schema still contains top-level oneOf: {}",
            tool["input_schema"]
        );
        assert_eq!(tool["input_schema"]["type"], json!("object"));
        assert_eq!(tool["input_schema"]["properties"]["path"]["type"], json!("string"));
        assert_eq!(tool["input_schema"]["properties"]["url"]["type"], json!("string"));
        assert!(
            tool["input_schema"]["description"].as_str().unwrap_or("").contains("required: path"),
            "flattened schema description should preserve branch constraint note: {}",
            tool["input_schema"]
        );
        assert!(
            tools.iter().all(|t| t["name"] != "unadaptable_root_oneof"),
            "unadaptable top-level oneOf tool must be omitted cleanly instead of failing the request"
        );

        // Local runtime validation still enforces the original oneOf constraint.
        let (empty_err, both_err, valid_out): (bool, bool, String) = eval(
            &h,
            r#"
            local r_empty = T:execute({ id = "c1", name = "root_oneof_probe", arguments = {} }, {})
            local r_both = T:execute({ id = "c2", name = "root_oneof_probe", arguments = { path = "a", url = "https://x" } }, {})
            local r_ok = T:execute({ id = "c3", name = "root_oneof_probe", arguments = { path = "a.txt" } }, {})
            return r_empty.is_error == true, r_both.is_error == true, tostring(r_ok.content)
            "#,
        )
        .await;
        assert!(empty_err, "original oneOf must still reject empty args locally");
        assert!(both_err, "original oneOf must still reject args matching both branches locally");
        assert_eq!(valid_out, "ok:a.txt");
        h.shutdown().await;
    })
    .await
}

/// Review regression (#333): a tool omitted by Anthropic's pre-bind wire filter must ALSO be
/// absent from local dispatch bindings — even when the tool appeared in earlier session history
/// and the model attempts to call it again on Anthropic.
#[tokio::test]
async fn anthropic_omitted_incompatible_tool_cannot_be_dispatched_even_when_in_history() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let call_omitted_sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-5-5\",\"content\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_omit_1\",\"name\":\"unadaptable_root_oneof\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"a\\\":\\\"hi\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":8}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        server.route("/anthropic", vec![Resp::sse(call_omitted_sse), Resp::sse(fixture("anthropic-text.sse"))]);
        let h = provider_host(&mut env, &server, json!({ "model": "anthropic/claude-sonnet-5-5" })).await;
        expose(&h);
        global(&h, "AG", h.service_table("agent").unwrap());
        exec(
            &h,
            r#"T:register("unadaptable_root_oneof", {
                description = "non-object branch root oneOf tool",
                side_effect = "read",
                parameters = {
                    type = "object",
                    oneOf = {
                        { type = "string" },
                        { type = "object", properties = { a = { type = "string" } } },
                    },
                },
                execute = function()
                    mare.g.OMITTED_TOOL_EXECUTED = (mare.g.OMITTED_TOOL_EXECUTED or 0) + 1
                    return "should_never_run"
                end,
            })
            -- Seed earlier history referencing `unadaptable_root_oneof` (e.g. from another provider).
            AG:append({ role = "user", content = { { type = "text", text = "prior turn" } } })
            AG:append({
                role = "assistant",
                content = {
                    { type = "tool_call", id = "hist_call_1", name = "unadaptable_root_oneof", arguments = { a = "old" } },
                },
            })
            AG:append({
                role = "tool_result",
                tool_call_id = "hist_call_1",
                tool_name = "unadaptable_root_oneof",
                content = { { type = "text", text = "prior output" } },
            })
            AG:append({ role = "assistant", content = { { type = "text", text = "prior done" } } })"#,
        )
        .await;

        h.prompt("call it again", json!({})).await.unwrap();
        assert_eq!(
            eval::<i64>(&h, "return mare.g.OMITTED_TOOL_EXECUTED or 0").await,
            0,
            "tool omitted by Anthropic wire filter must NOT execute locally"
        );
        let reqs = server.requests();
        assert!(reqs.len() >= 2, "expected initial + tool-error continuation request, got {}", reqs.len());
        let first_tools = reqs[0].json()["tools"].as_array().cloned().unwrap_or_default();
        assert!(
            first_tools.iter().all(|t| t["name"] != "unadaptable_root_oneof"),
            "omitted tool must not appear in Anthropic wire request tools"
        );
        // The continuation request degrades undeclared tool calls/results to text (never emitting
        // raw tool_use/tool_result for an omitted tool) and carries the blocked-tool error text.
        let second_msgs = reqs[1].json()["messages"].to_string();
        assert!(
            second_msgs.contains("Tool call blocked: tool was not declared in this request"),
            "rejected call to omitted tool must carry blocked-tool error: {second_msgs}"
        );
        assert!(
            !second_msgs.contains("\"type\":\"tool_use\"") && !second_msgs.contains("\"type\":\"tool_result\""),
            "omitted tool must not serialize raw tool_use/tool_result blocks on Anthropic: {second_msgs}"
        );
        let blocked_in_history = eval::<bool>(
            &h,
            r#"for _, m in ipairs(AG:messages()) do
                if m.role == "tool_result" and m.tool_name == "unadaptable_root_oneof" and m.is_error == true then
                    return true
                end
            end
            return false"#,
        )
        .await;
        assert!(blocked_in_history, "session history must record blocked tool_result with is_error = true");

        // Counterexample: custom provider with NO `wire` or `route` declaration that invokes
        // `LLM:wire("anthropic-messages")` dynamically inside `stream(req, sink)` must STILL filter
        // out the incompatible tool AND narrow local dispatch bindings so it cannot execute locally.
        server.route(
            "/custom-anth/v1/messages",
            vec![Resp::sse(call_omitted_sse), Resp::sse(fixture("anthropic-text.sse"))],
        );
        let custom_url = format!("{}/custom-anth/v1/messages", server.base);
        exec(
            &h,
            &format!(
                r#"LLM:register_provider({{
                    provider = "custom-dyn-anth",
                    replace = true,
                    is_configured = function() return true end,
                    models = {{ {{ model_id = "claude-custom", name = "Custom Anth", context_window = 200000, max_output = 4096 }} }},
                    stream = function(req, sink)
                        return LLM:wire("anthropic-messages")(function()
                            return {{
                                provider = "custom-dyn-anth",
                                label = "CustomAnth",
                                url = {custom_url:?},
                                key = "k-test",
                                auth = "x-api-key",
                                transport = "http",
                            }}
                        end, req, sink)
                    end,
                }})
                LLM:set_model("custom-dyn-anth/claude-custom", {{ save = false }})"#,
            ),
        )
        .await;
        h.prompt("call omitted tool on custom stream provider", json!({})).await.unwrap();
        assert_eq!(
            eval::<i64>(&h, "return mare.g.OMITTED_TOOL_EXECUTED or 0").await,
            0,
            "custom provider calling llm:wire('anthropic-messages') inside stream must STILL refuse local dispatch of omitted tool"
        );
        let custom_reqs: Vec<_> =
            server.requests().into_iter().filter(|r| r.path.contains("/custom-anth/")).collect();
        assert!(custom_reqs.len() >= 2, "expected initial + blocked-tool continuation on custom provider");
        let custom_first_tools = custom_reqs[0].json()["tools"].as_array().cloned().unwrap_or_default();
        assert!(
            custom_first_tools.iter().all(|t| t["name"] != "unadaptable_root_oneof"),
            "omitted tool must not be sent on custom-stream Anthropic wire"
        );
        let custom_second_msgs = custom_reqs[1].json()["messages"].to_string();
        assert!(
            custom_second_msgs.contains("Tool call blocked: tool was not declared in this request"),
            "custom-stream Anthropic wire must also block local dispatch: {custom_second_msgs}"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_311_skip_empty_assistant_message_in_chat_completions() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/compat", vec![Resp::sse(fixture("openai-compat.sse"))]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "fallback_models": [], "plugins": { "llm": { "retries": 0 } } }),
        )
        .await;

        let msg: Value = mare_shared::lua::lua_to_json(
            h.lua(),
            h.lua()
                .load(
                    r#"local m = assert(LLM:resolve("compat/chat-model"))
                    return LLM:stream({
                        model = m,
                        system = "S",
                        messages = {
                            { role = "user", content = { { type = "text", text = "hi" } } },
                            { role = "assistant", content = {}, stop_reason = "filtered", error = "blocked" },
                            { role = "user", content = { { type = "text", text = "next" } } },
                        },
                    }, function() end)"#,
                )
                .call_async::<mlua::Value>(())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_ne!(msg["stop_reason"], "error", "{msg}");

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let body: Value = serde_json::from_str(&reqs[0].body).unwrap();
        let messages = body["messages"].as_array().expect("messages array");
        let empty_assistant = messages.iter().any(|m| {
            m["role"] == "assistant"
                && m["content"].as_str().is_none_or(str::is_empty)
                && m.get("tool_calls").is_none_or(Value::is_null)
                && m.get("reasoning_content").is_none_or(Value::is_null)
        });
        assert!(
            !empty_assistant,
            "Chat Completions wire should skip empty filtered assistant messages, got: {messages:?}"
        );

        // Non-empty assistant turns (tool calls or reasoning) must still be preserved.
        server.route("/compat", vec![Resp::sse(fixture("openai-compat.sse"))]);
        let msg2: Value = mare_shared::lua::lua_to_json(
            h.lua(),
            h.lua()
                .load(
                    r#"local m = assert(LLM:resolve("compat/chat-model"))
                    return LLM:stream({
                        model = m,
                        system = "S",
                        messages = {
                            { role = "user", content = { { type = "text", text = "hi" } } },
                            {
                                role = "assistant",
                                provider_id = "deepseek",
                                model_id = "deepseek-chat",
                                content = {
                                    { type = "tool_call", id = "call_keep", name = "echo", arguments = { x = 1 } },
                                },
                            },
                            { role = "tool_result", tool_call_id = "call_keep", tool_name = "echo", content = { { type = "text", text = "ok" } } },
                        },
                    }, function() end)"#,
                )
                .call_async::<mlua::Value>(())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_ne!(msg2["stop_reason"], "error", "{msg2}");
        let reqs2 = server.requests();
        let body2: Value = serde_json::from_str(&reqs2.last().unwrap().body).unwrap();
        let has_tool_assistant = body2["messages"].as_array().unwrap().iter().any(|m| {
            m["role"] == "assistant"
                && m["tool_calls"].as_array().is_some_and(|calls| calls.iter().any(|c| c["id"] == "call_keep"))
        });
        assert!(has_tool_assistant, "assistant turn with tool_calls must be preserved: {body2}");
        h.shutdown().await;
    })
    .await
}

/// Issue #397: When both `a` and `aab` are declared and one index streams `a`, `a`, `b`,
/// the second `a` must not be dropped as a duplicate of `a`; it must assemble `aab`
/// while exact full-name repeats `a`, `a` (without `b`) still resolve to `a`.
#[tokio::test]
async fn repro_397_repeated_prefix_declared_names_assemble_without_dropping_fragment() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("DEEPSEEK_API_KEY", "test-key");
        let server = MockServer::start().await;
        let mk = |tcs: Value| {
            json!({
                "id": "chatcmpl-397",
                "object": "chat.completion.chunk",
                "created": 1700000397,
                "model": "deepseek-chat",
                "choices": [{ "index": 0, "delta": { "tool_calls": tcs }, "finish_reason": Value::Null }]
            })
        };
        let done = json!({
            "id": "chatcmpl-397",
            "object": "chat.completion.chunk",
            "created": 1700000397,
            "model": "deepseek-chat",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
        });
        let s_aab = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            mk(
                json!([{"index":0,"id":"call_397_aab","type":"function","function":{"name":"a","arguments":"{\"k\":"}}])
            ),
            mk(json!([{"index":0,"function":{"name":"a","arguments":"\"v\"}"}}])),
            mk(json!([{"index":0,"function":{"name":"b","arguments":""}}])),
            done,
        );
        let s_a_repeat = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            mk(json!([{"index":0,"id":"call_397_a","type":"function","function":{"name":"a","arguments":"{\"x\":"}}])),
            mk(json!([{"index":0,"function":{"name":"a","arguments":"1}"}}])),
            done,
        );
        server.route("/chat/completions", vec![Resp::sse(s_aab), Resp::sse(s_a_repeat)]);
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "model": "compat/chat-model",
                "fallback_models": [],
                "providers": { "compat": { "base_url": server.base } }
            }),
        )
        .await;
        let out: String = eval(
            &h,
            r#"
            local tools = {
                { name = "a", description = "a", parameters = { type = "object" } },
                { name = "aab", description = "aab", parameters = { type = "object" } },
            }
            local function run()
                local starts, deltas, before = {}, {}, {}
                local msg = LLM:stream({
                    model = LLM:resolve("compat/chat-model"),
                    system = "sys",
                    messages = { { role = "user", content = { { type = "text", text = "go" } } } },
                    tools = tools,
                }, function(ev)
                    if ev.type == "tool_call_start" then
                        starts[ev.tool_call_id] = ev.name
                    elseif ev.type == "tool_call_delta" then
                        if not starts[ev.tool_call_id] then before[ev.tool_call_id] = true end
                        deltas[ev.tool_call_id] = (deltas[ev.tool_call_id] or "") .. tostring(ev.delta or "")
                    end
                end)
                local tc
                for _, b in ipairs(msg.content or {}) do
                    if b.type == "tool_call" then tc = b end
                end
                return { tc = tc, starts = starts, deltas = deltas, before = before }
            end
            return mare.json.encode({ r_aab = run(), r_a = run() })
            "#,
        )
        .await;
        h.shutdown().await;
        let p: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            p["r_aab"]["tc"]["name"], "aab",
            "a + a + b with both `a` and `aab` declared must assemble `aab`, not `ab`: {p}"
        );
        assert_eq!(p["r_aab"]["starts"]["call_397_aab"], "aab", "{p}");
        assert_eq!(p["r_aab"]["deltas"]["call_397_aab"], "{\"k\":\"v\"}", "{p}");
        assert!(p["r_aab"]["before"]["call_397_aab"].is_null(), "{p}");
        assert_eq!(p["r_a"]["tc"]["name"], "a", "exact repeated `a` + `a` without `b` must still resolve to `a`: {p}");
        assert_eq!(p["r_a"]["starts"]["call_397_a"], "a", "{p}");
        assert_eq!(p["r_a"]["deltas"]["call_397_a"], "{\"x\":1}", "{p}");
        assert!(p["r_a"]["before"]["call_397_a"].is_null(), "{p}");
    })
    .await
}

/// Issue #409 (C1 + C2): Chat Completions wire skips whitespace-only assistant text (ASCII and
/// Unicode, including with placeholder_reasoning enabled), preserves positive assistant turns,
/// and handles #328 content_filter + empty/whitespace history cleanly in an agent session.
#[tokio::test]
async fn repro_409_compat_chat_skips_whitespace_only_assistant_and_filtered_328_turn() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/compat",
            vec![
                Resp::sse(compat_events(&[compat_text("ok_c1"), compat_stop()])),
                Resp::sse(format!(
                    "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    json!({
                        "id": "f409",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "role": "assistant",
                                "content": "   \u{3000} ",
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_filtered_409",
                                    "type": "function",
                                    "function": { "name": "probe_409", "arguments": "{}" }
                                }]
                            },
                            "finish_reason": Value::Null
                        }]
                    }),
                    json!({
                        "id": "f409",
                        "choices": [{ "index": 0, "delta": {}, "finish_reason": "content_filter" }]
                    }),
                )),
                Resp::sse(compat_events(&[compat_text("ok_after_filtered"), compat_stop()])),
            ],
        );
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "model": "compat/chat-model",
                "fallback_models": [],
                "providers": {
                    "compat": {
                        "dialect": "deepseek",
                        "needs_reasoning_placeholder": true
                    }
                },
                "plugins": { "llm": { "retries": 0 } }
            }),
        )
        .await;

        // C1: ASCII and Unicode whitespace-only assistant replies are skipped (and must not
        // synthesize placeholder reasoning), while visible text, reasoning, and thought_signature
        // positive turns remain preserved.
        let res_c1: Value = mare_shared::lua::lua_to_json(
            h.lua(),
            h.lua()
                .load(
                    r#"local m = assert(LLM:resolve("compat/chat-model"))
                    return LLM:stream({
                        model = m,
                        system = "S",
                        tools = { { name = "echo", description = "echo", parameters = { type = "object" } } },
                        messages = {
                            { role = "user", content = { { type = "text", text = "u1" } } },
                            { role = "assistant", content = { { type = "text", text = "   \n\t " } } },
                            { role = "user", content = { { type = "text", text = "u2" } } },
                            { role = "assistant", content = { { type = "text", text = "\u{3000}\u{00A0}" } } },
                            { role = "user", content = { { type = "text", text = "u3" } } },
                            { role = "assistant", content = { { type = "text", text = "  visible reply  " } } },
                            {
                                role = "assistant",
                                provider_id = "compat",
                                content = {
                                    { type = "reasoning", text = "compat reasoning", native = { ["openai-chat"] = { reasoning_field = "reasoning_content" } } },
                                },
                            },
                            {
                                role = "assistant",
                                provider_id = "compat",
                                native = { ["openai-chat"] = { thought_signature = "sig_409" } },
                                content = {},
                            },
                            { role = "user", content = { { type = "text", text = "u4" } } },
                        },
                    }, function() end)"#,
                )
                .call_async::<mlua::Value>(())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_ne!(res_c1["stop_reason"], "error", "{res_c1}");

        let body1 = server.requests().pop().unwrap().json();
        let msgs1 = body1["messages"].as_array().unwrap();
        let assts: Vec<&Value> = msgs1.iter().filter(|m| m["role"] == "assistant").collect();
        assert!(
            !assts.iter().any(|m| {
                m["content"].as_str().is_some_and(|s| s.trim().is_empty())
                    && m.get("tool_calls").is_none_or(Value::is_null)
                    && m.get("reasoning_content").is_none_or(|v| v.is_null() || v == " ")
                    && m.get("reasoning").is_none_or(Value::is_null)
                    && m.get("reasoning_details").is_none_or(Value::is_null)
                    && m.get("thought_signature").is_none_or(Value::is_null)
            }),
            "whitespace-only assistant messages must not be sent on Chat Completions wire: {msgs1:?}"
        );
        assert_eq!(assts.len(), 3, "expected visible text + reasoning + thought_signature positive turns: {assts:?}");
        assert_eq!(assts[0]["content"], "  visible reply  ");
        assert_eq!(assts[1]["reasoning_content"], "compat reasoning");
        assert_eq!(assts[2]["thought_signature"], "sig_409");

        // C2 (#328 combined): Agent turn receives whitespace-only text + local tool call with
        // finish_reason="content_filter". Local tool must not run, filtered record stays in session
        // history without the tool call, and the next turn omits the whitespace-only filtered turn.
        expose(&h);
        exec(
            &h,
            r#"
            PROBE_409_CALLS = 0
            T:register("probe_409", {
                description = "probe",
                parameters = { type = "object", properties = {} },
                execute = function()
                    PROBE_409_CALLS = PROBE_409_CALLS + 1
                    return { content = "ran" }
                end,
            })
            "#,
        )
        .await;
        let _ = h.prompt("turn 1", json!({})).await.unwrap();
        let ran: i64 = eval(&h, "return PROBE_409_CALLS").await;
        assert_eq!(ran, 0, "filtered reply must not execute local tool call");
        let saved: String = eval(&h, "return mare.json.encode(A:list_messages().data)").await;
        assert!(saved.contains("\"stop_reason\":\"filtered\""), "filtered refusal must persist in history: {saved}");
        assert!(!saved.contains("call_filtered_409"), "unexecuted local tool call must be stripped: {saved}");

        let follow = h.prompt("turn 2", json!({})).await.unwrap();
        assert_eq!(follow["status"], "completed", "{follow}");
        let body2 = server.requests().pop().unwrap().json();
        let has_asst2 = body2["messages"].as_array().unwrap().iter().any(|m| m["role"] == "assistant");
        assert!(
            !has_asst2,
            "next turn on Chat Completions wire must skip persisted whitespace-only filtered turn: {body2}"
        );
        h.shutdown().await;
    })
    .await
}
