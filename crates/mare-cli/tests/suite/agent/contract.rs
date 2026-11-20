//! Guard the built-in agent contract against drift from its provider.

#[test]
fn agent_contract_is_full_and_lists_every_provider_method() {
    let lua = mlua::Lua::new();
    let value: mlua::Value = lua.load(mare_plugin::service_contracts_lua().as_ref()).eval().unwrap();
    let contracts = mare_kernel::contracts::parse_contracts(&lua, value).unwrap();
    let contract = contracts.get("agent").expect("agent contract exists");
    assert!(contract.full, "agent contract must be full");
    for (name, method) in &contract.methods {
        if matches!(
            name.as_str(),
            "prompt"
                | "steer"
                | "cancel"
                | "continue"
                | "wait"
                | "get"
                | "list_queue"
                | "update_queued"
                | "delete_queued"
                | "list_messages"
        ) {
            assert!(method.remote(), "agent.{name} must be RPC-exposed");
            assert!(method.typed, "agent.{name} must be typed");
            let expected_access =
                if matches!(name.as_str(), "update_queued" | "delete_queued") { "primary" } else { "peer" };
            assert_eq!(method.access_name(), expected_access, "agent.{name} access mismatch");
        } else if method.baseline {
            assert!(!method.remote(), "agent.{name} must not be RPC-exposed");
            assert_eq!(method.expose, mare_kernel::contracts::Expose::Spi, "agent.{name} must be SPI");
            assert_eq!(method.access_name(), "primary", "agent.{name} baseline cut must stay primary");
        } else if matches!(name.as_str(), "submit" | "steer_input" | "resume" | "rewrite_queued" | "messages") {
            assert!(!method.remote(), "agent.{name} must not be RPC-exposed");
            assert_eq!(method.expose, mare_kernel::contracts::Expose::Spi, "agent.{name} must be SPI");
            assert!(!method.access_declared, "agent.{name} SPI must omit access");
            assert!(!method.typed, "agent.{name} must stay untyped");
        } else {
            assert!(!method.remote(), "agent.{name} must not be RPC-exposed");
            assert_eq!(method.access_name(), "primary", "agent.{name} must default to primary");
            assert!(!method.typed, "agent.{name} must stay untyped");
        }
    }

    // Capture the real provider table before the kernel admits it, so an undeclared method is
    // reported even when a full contract would refuse the provider's registration entirely.
    let package: mlua::Table = lua.globals().get("package").unwrap();
    let preload: mlua::Table = package.get("preload").unwrap();
    for (name, source) in [
        ("agent.service", include_str!("../../../../mare-plugin/preset/plugins/lua/agent/service.lua")),
        (
            "agent.service_validate",
            include_str!("../../../../mare-plugin/preset/plugins/lua/agent/service_validate.lua"),
        ),
        ("agent.service_session", include_str!("../../../../mare-plugin/preset/plugins/lua/agent/service_session.lua")),
        ("agent.service_events", include_str!("../../../../mare-plugin/preset/plugins/lua/agent/service_events.lua")),
        ("agent.wakeup", include_str!("../../../../mare-plugin/preset/plugins/lua/agent/wakeup.lua")),
    ] {
        preload.set(name, lua.load(source).set_name(name).into_function().unwrap()).unwrap();
    }
    let provider: mlua::Table = lua
        .load(
            r#"
            local captured
            mare = { task = { session_error = function() end } }
            package.loaded['agent.outcome'] = {}
            package.loaded['mare_lib.table_revision'] = {}
            package.loaded['mare_lib'] = { service = function(_, name, value)
                assert(name == 'agent')
                captured = value
            end }
            local ctx = { on = function() end, inject = function() end, effect = function() end }
            local D = {
                ctx = ctx, cfg = {}, A = {}, persist = {}, inputs = {}, loop = {},
                activity = {}, steps = {}, follow = {},
            }
            require('agent.service')(D)
            assert(captured, 'agent provider was not published')
            return captured
            "#,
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
    assert!(undeclared.is_empty(), "agent provider methods missing from contract: {undeclared:?}");
}
