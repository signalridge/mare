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

    let expected = ["start", "list", "get", "wait", "steer", "cancel"];
    assert_eq!(contract.methods.len(), expected.len(), "unexpected method count: {:?}", contract.methods.keys());
    for name in expected {
        let method = contract.methods.get(name).unwrap_or_else(|| panic!("missing method `{name}`"));
        assert!(method.remote(), "subagent.{name} must be RPC-exposed");
        assert!(method.typed, "subagent.{name} must be typed");
        assert_eq!(method.access_name(), "peer", "subagent.{name} must be peer-grantable");
        assert_eq!(method.scope_name(), "session", "subagent.{name} must be session-scoped");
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
        let h = env
            .host()
            .builtins(&["subagent"])
            .faux(json!([{ "text": "alpha-ok" }, { "text": "beta-ok" }]))
            .no_session()
            .build()
            .await;
        expose(&h);
        let summary: String = eval(
            &h,
            r#"
            assert(mare.agent == nil, "mare.agent must be removed without dual path")
            assert(type(mare.subagent) == "table" and type(mare.subagent.spawn) == "function")
            local svc = C.cordis:get("subagent")
            assert(svc, "subagent service must be published")

            local a = svc:start({ prompt = "one", name = "alpha" })
            assert(type(a.subagent_id) == "string" and a.subagent_id ~= "")
            assert(a.id == nil and a.session_id == nil and a.numericId == nil and a.childSessionId == nil)

            local dup_ok, dup_err = pcall(function() return svc:start({ prompt = "dup", name = "alpha" }) end)
            assert(not dup_ok and dup_err.code == "subagent.duplicate_name", tostring(dup_err))

            local b = svc:start({ prompt = "two", name = "beta" })
            local page1 = svc:list({ limit = 1 })
            assert(#page1.data == 1 and type(page1.next_cursor) == "string", "expected cursor page")
            local page2 = svc:list({ cursor = page1.next_cursor, limit = 1 })
            assert(#page2.data == 1 and page1.data[1].subagent_id ~= page2.data[1].subagent_id)

            local got = svc:get(a.subagent_id)
            assert(got.subagent_id == a.subagent_id and got.name == "alpha")

            local miss_ok, miss_err = pcall(function() return svc:get("missing-subagent-id") end)
            assert(not miss_ok and miss_err.code == "subagent.unknown_subagent", tostring(miss_err))

            local w1 = svc:wait(a.subagent_id, { timeout_ms = 10000 })
            local w2 = svc:wait(b.subagent_id, { timeout_ms = 10000 })
            assert(w1.subagent_id == a.subagent_id and w1.status == "completed" and w1.timed_out == false)
            assert(w2.subagent_id == b.subagent_id and w2.status == "completed")

            local bad_cur_ok, bad_cur_err = pcall(function() return svc:list({ cursor = "1e999" }) end)
            assert(not bad_cur_ok and bad_cur_err.code == "invalid_arguments", tostring(bad_cur_err))
            local neg_ok, neg_err = pcall(function() return svc:wait(a.subagent_id, { timeout_ms = -1 }) end)
            assert(not neg_ok and neg_err.code == "invalid_arguments", tostring(neg_err))
            local steer_ok, steer_err = pcall(function() return svc:steer(a.subagent_id, "too-late") end)
            assert(not steer_ok and steer_err.code == "subagent.steer_rejected", tostring(steer_err))
            local cancel_done = svc:cancel(a.subagent_id)
            assert(next(cancel_done) == nil)
            return a.name .. ":" .. b.name
            "#,
        )
        .await;
        assert_eq!(summary, "alpha:beta");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_service_cancel_zero_timeout_steer_full_and_identity_by_session_id() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["subagent"])
            .faux(json!([
                { "tool_calls": [{ "name": "slow_hold", "arguments": {} }] },
                { "text": "finished" }
            ]))
            .config(json!({ "agents": { "max_active": 1 } }))
            .build()
            .await;
        expose(&h);
        let ok: String = eval(
            &h,
            r#"
            T:register("slow_hold", {
              description = "Hold child open briefly",
              parameters = { type = "object", properties = {} },
              execute = function(_, tctx)
                mare.task.sleep(3000, tctx.cancel)
                return { content = "ok" }
              end,
            })
            local svc = C.cordis:get("subagent")
            S:create()
            local parent = S:info()
            assert(parent and parent.id)
            local child = svc:start({ prompt = "hold", name = "held-worker" })
            local ident = mare.subagent.identity(child.subagent_id)
            assert(ident and ident.child_session_id == child.subagent_id, "identity must accept subagent_id string")

            local z = svc:wait(child.subagent_id, { timeout_ms = 0 })
            assert(z.timed_out == true and z.status == "running", "zero timeout must return running immediately")

            local rej_ok, rej_err = pcall(function() return svc:start({ prompt = "over-cap" }) end)
            assert(not rej_ok and rej_err.code == "subagent.spawn_rejected", tostring(rej_err))

            for i = 1, 64 do
              local s = svc:steer(child.subagent_id, "s-" .. i)
              assert(next(s) == nil)
            end
            local full_ok, full_err = pcall(function() return svc:steer(child.subagent_id, "overflow") end)
            assert(not full_ok and full_err.code == "subagent.steer_rejected", tostring(full_err))

            local c1 = svc:cancel(child.subagent_id)
            assert(next(c1) == nil)
            local c2 = svc:cancel(child.subagent_id)
            assert(next(c2) == nil)
            local w = svc:wait(child.subagent_id, { timeout_ms = 5000 })
            assert(w.status == "cancelled" or w.status == "completed")
            return "ok"
            "#,
        )
        .await;
        assert_eq!(ok, "ok");
        h.shutdown().await;
    })
    .await;
}
