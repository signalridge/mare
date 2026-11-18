//! Guard the built-in subagent contract against drift from its provider and verify contract behavior.

use crate::common::*;
use serde_json::json;

#[test]
fn subagent_contract_is_full_and_lists_every_provider_method() {
    let lua = mlua::Lua::new();
    let value: mlua::Value = lua.load(mare_plugin::service_contracts_lua().as_ref()).eval().unwrap();
    let contracts = mare_kernel::contracts::parse_contracts(&lua, value).unwrap();
    let contract = contracts.get("subagent").expect("subagent contract exists");
    assert!(contract.full, "subagent contract must be full");

    let expected = ["spawn", "list", "get", "wait", "steer", "cancel"];
    assert_eq!(contract.methods.len(), expected.len(), "unexpected method count: {:?}", contract.methods.keys());
    for name in expected {
        let method = contract.methods.get(name).unwrap_or_else(|| panic!("missing method `{name}`"));
        assert!(method.remote(), "subagent.{name} must be RPC-exposed");
        assert!(method.typed, "subagent.{name} must be typed");
        assert_eq!(method.access_name(), "peer", "subagent.{name} must be peer-grantable");
        assert_eq!(method.scope_name(), "host", "subagent.{name} must be host-scoped");
    }

    let provider: mlua::Table = lua
        .load(
            r#"
            local captured
            mare = mare or {}
            package.loaded['mare_lib'] = {
                followers = function() return {} end,
                fail = function(code, message) error({ code = code, message = message }, 0) end,
                service = function(_, name, value)
                    assert(name == 'subagent')
                    captured = value
                    return value
                end,
            }
            local ctx = {
                tools = { register = function() end },
                provide = function() end,
                spawn = function() end,
            }
            local plugin = assert(load([[PLUGIN_SRC]], '=subagent'))()
            plugin.apply(ctx, { notify_inline_bytes = 4096 })
            assert(captured, 'subagent provider was not published')
            return captured
            "#
            .replace("PLUGIN_SRC", include_str!("../../../../mare-plugin/preset/plugins/subagent.lua")),
        )
        .eval()
        .unwrap();

    let mut undeclared = Vec::new();
    for pair in provider.pairs::<mlua::Value, mlua::Value>() {
        let (key, value) = pair.unwrap();
        if let (mlua::Value::String(key), mlua::Value::Function(_)) = (key, value) {
            let name = key.to_string_lossy();
            if !name.starts_with('_') && !contract.methods.contains_key(&name) {
                undeclared.push(name);
            }
        }
    }
    undeclared.sort();
    assert!(undeclared.is_empty(), "subagent provider methods missing from contract: {undeclared:?}");
}

#[tokio::test]
async fn subagent_service_methods_paginate_and_raise_coded_errors() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "alpha-ok" }, { "text": "beta-ok" }])).no_session().build().await;
        expose(&h);
        let summary: String = eval(
            &h,
            r#"
            assert(mare.agent == nil, "mare.agent must be removed without dual path")
            assert(type(mare.subagent) == "table" and type(mare.subagent.spawn) == "function")
            local svc = C.cordis:get("subagent")
            assert(svc, "subagent service must be published")

            local a = svc:spawn({ prompt = "one", name = "alpha" })
            assert(type(a.session_id) == "string" and a.session_id ~= "")
            assert(a.id == nil and a.numericId == nil and a.childSessionId == nil)

            local dup_ok, dup_err = pcall(function() return svc:spawn({ prompt = "dup", name = "alpha" }) end)
            assert(not dup_ok and dup_err.code == "subagent.duplicate_name", tostring(dup_err))

            local b = svc:spawn({ prompt = "two", name = "beta" })
            local page1 = svc:list({ limit = 1 })
            assert(#page1.data == 1 and type(page1.next_cursor) == "string", "expected cursor page")
            local page2 = svc:list({ cursor = page1.next_cursor, limit = 1 })
            assert(#page2.data == 1 and page1.data[1].session_id ~= page2.data[1].session_id)

            local got = svc:get(a.session_id)
            assert(got.session_id == a.session_id and got.name == "alpha")

            local miss_ok, miss_err = pcall(function() return svc:get("missing-session-id") end)
            assert(not miss_ok and miss_err.code == "subagent.unknown_subagent", tostring(miss_err))

            local w1 = svc:wait(a.session_id, { timeout_ms = 10000 })
            local w2 = svc:wait(b.session_id, { timeout_ms = 10000 })
            assert(w1.session_id == a.session_id and w1.status == "completed" and w1.timed_out == false)
            assert(w2.session_id == b.session_id and w2.status == "completed")
            return a.name .. ":" .. b.name
            "#,
        )
        .await;
        assert_eq!(summary, "alpha:beta");
        h.shutdown().await;
    })
    .await;
}
