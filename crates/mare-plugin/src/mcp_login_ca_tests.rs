//! `/mcp login` forwards the server's `tls.ca_bundle` to `mare.mcp.oauth_begin`.

use mlua::{Function, Lua, Table};

#[test]
fn mcp_login_forwards_the_server_ca_bundle_to_oauth_begin() -> mlua::Result<()> {
    let lua = Lua::new();
    lua.load(include_str!("../preset/core_table.lua")).exec()?;
    lua.load(
        r#"
        CAPTURED = nil
        mare = {
            mcp = {
                redact = function(s) return s end,
                oauth_begin = function(url, key, opts)
                    CAPTURED = { url = url, key = key, opts = opts }
                    return {
                        url = "https://auth.example/authorize",
                        redirect = "http://127.0.0.1:9/callback",
                        finish = function() end,
                        paste = function() end,
                    }
                end,
            },
            proc = { open = function() end },
            task = { token = function() return nil end },
            env = { get = function() return nil end },
            ui = { connected = function() return false end, notify = function() end },
        }
        D = {
            ctx = {},
            cfg = {},
            servers = {
                srv = {
                    name = "srv",
                    srv = {
                        url = "https://mcp.example/mcp",
                        oauth = { client_id = "pre-client", scopes = { "read" } },
                        tls = { ca_bundle = "/tmp/example-ca.pem" },
                    },
                    state = "idle",
                    source = "config",
                    tier = "deferred",
                    tools = {},
                },
            },
            approvals = {
                approved = function() return true end,
                approve = function() end,
                enabled = function() return true end,
                set_enabled = function() end,
            },
            config = { order = { "srv" }, blocked = function() return nil end },
            exposure = { eager = function() return false end, tool_tier = function() end },
            connection = {
                connect = function() end,
                client_of = function() end,
                unregister = function() end,
                fail = function() end,
                handle_request_error = function() return nil end,
                disconnect = function() end,
                clear_backoff = function() end,
                in_refresh_backoff = function() return false end,
            },
            startup = { after_approval = function() end },
            SOURCE_RANK = { config = 4 },
        }
        "#,
    )
    .exec()?;

    let install: Function = lua.load(include_str!("../preset/plugins/lua/mcp/actions.lua")).eval()?;
    let d: Table = lua.globals().get("D")?;
    let module: Table = install.call(d.clone())?;
    let actions: Table = module.get("actions")?;
    let login: Function = actions.get("login")?;
    let on_url: Function = mare_shared::lua::reg::test_sync_fn(&lua, |_, _: String| Ok(()))?;
    login.call::<()>(("srv", on_url))?;

    let captured: Table = lua.globals().get("CAPTURED")?;
    assert_eq!(captured.get::<String>("url")?, "https://mcp.example/mcp");
    assert_eq!(captured.get::<String>("key")?, "srv");
    let opts: Table = captured.get("opts")?;
    assert_eq!(opts.get::<String>("client_id")?, "pre-client");
    let tls: Table = opts.get("tls")?;
    assert_eq!(tls.get::<String>("ca_bundle")?, "/tmp/example-ca.pem");
    lua.load(
        r#"
        assert(CAPTURED.opts ~= D.servers.srv.srv.oauth, "login options must be a copy")
        assert(D.servers.srv.srv.oauth.tls == nil, "the server's oauth table must not be mutated")
        "#,
    )
    .exec()?;
    Ok(())
}
