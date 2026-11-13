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

/// Parser state is reachable through each built-in's M.new_parser. Exercise raw table operations
/// while a stream is active, including the effect of a caller replacing an accumulated field.
#[tokio::test]
async fn parser_state_is_opaque_during_streaming() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        for (name, global_name) in [
            ("provider-anthropic", "ANTHROPIC"),
            ("provider-openai", "RESPONSES"),
            ("provider-openai-compat", "COMPAT"),
            ("provider-google", "GOOGLE"),
        ] {
            let def = h.kernel.def(name).unwrap();
            global(&h, global_name, def.table.get::<mlua::Table>("M").unwrap());
        }
        let checks: String = eval(
            &h,
            r#"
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
        for (name, global_name) in [
            ("provider-anthropic", "ANTHROPIC"),
            ("provider-openai", "RESPONSES"),
            ("provider-openai-compat", "COMPAT"),
            ("provider-google", "GOOGLE"),
        ] {
            let def = h.kernel.def(name).unwrap();
            global(&h, global_name, def.table.get::<mlua::Table>("M").unwrap());
        }
        let result: bool = eval(&h, r#"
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
assert(am.content[1].text == "starté" and am.content[1].signature == "sig")
assert(am.content[2].arguments.x == "yes" and am.content[2].json == nil and am.stop_reason == "tool_use" and am.usage.output == 3)
assert(mare.json.decode(mare.json.encode(am)).content[1].text == "starté")
check(aev, {{type="thinking_delta", delta="é"}, {type="tool_call_start", id="id", name="f"},
 {type="tool_call_delta", id="id", delta='{"x":'}, {type="tool_call_delta", id="id", delta='"yes"}'}})
local rev = {}
local r = RESPONSES.new_parser(sink(rev))
feed(r, {type="response.output_item.added", item={type="function_call", id="item", call_id="id", name="f"}})
feed(r, {type="response.function_call_arguments.delta", item_id="item", delta='{"x":'})
feed(r, {type="response.function_call_arguments.delta", item_id="item", delta='"yes"}'})
feed(r, {type="response.output_item.done", item={type="function_call", call_id="id", name="f", arguments='{"x":"yes"}'}})
feed(r, {type="response.completed", response={usage={input_tokens=2, output_tokens=3}}})
local rm = r.finish()
assert(rm.content[1].arguments.x == "yes" and rm.stop_reason == "tool_use" and rm.usage.output == 3)
check(rev, {{type="tool_call_start", id="id", name="f"}, {type="tool_call_delta", id="id", delta='{"x":'}, {type="tool_call_delta", id="id", delta='"yes"}'}})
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
assert(cm.content[1].text == "é" and cm.content[2].text == "ab" and cm.content[3].arguments.x == "yes" and cm.stop_reason == "tool_use")
check(cev, {{type="thinking_delta", delta="é"}, {type="text_delta", delta="a"}, {type="text_delta", delta="b"},
 {type="tool_call_start", id="id", name="f"}, {type="tool_call_delta", id="id", delta='{"x":'}, {type="tool_call_delta", id="id", delta='"yes"}'}})
local gev = {}
local g = GOOGLE.new_parser(sink(gev))
feed(g, {candidates={{content={parts={{text="a"}, {text="é"}, {thought=true, text="think", thoughtSignature="sig"}, {functionCall={id="id", name="f", args={x="yes"}}}}}, finishReason="STOP"}}, usageMetadata={candidatesTokenCount=3}})
local gm = g.finish_message()
assert(gm.content[1].text == "aé" and gm.content[2].text == "think" and gm.content[2].signature == "sig")
assert(gm.content[3].arguments.x == "yes" and gm.stop_reason == "tool_use" and gm.usage.output == 3)
assert(mare.json.decode(mare.json.encode(gm)).content[1].text == "aé")
check(gev, {{type="text_delta", delta="a"}, {type="text_delta", delta="é"}, {type="thinking_delta", delta="think"}, {type="tool_call_start", id="id", name="f"}})
return true
"#).await;
        assert!(result);
        h.shutdown().await;
    }).await
}
