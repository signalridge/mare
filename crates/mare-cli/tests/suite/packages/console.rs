//! The Lua console surface: mare.g, local-only commands and mare init.

use super::*;

#[tokio::test]
async fn mare_g_survives_reload_and_hands_out_copies() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        exec(&h, r#"mare.g.counter = { n = 1, tags = { "a" } }"#).await;
        // a read is a copy: changing it doesn't change the stored value
        let n: i64 = eval(&h, r#"local c = mare.g.counter; c.n = 99; return mare.g.counter.n"#).await;
        assert_eq!(n, 1);
        // only plain data
        let bad: String = eval(&h, r#"local ok, e = pcall(function() mare.g.f = print end); return tostring(e)"#).await;
        assert!(bad.contains("only stores"), "{bad}");
        h.kernel.reload(None).await.unwrap();
        let after: i64 = eval(&h, "return mare.g.counter.n").await;
        assert_eq!(after, 1, "kept across /reload");
        h.shutdown().await;
    })
    .await
}

#[test]
fn local_only_commands_are_refused_over_rpc() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("lo.lua"),
        r#"return { name = "lo", inject = { "commands" }, apply = function(ctx)
  ctx.commands:register("safe-target", { run = function() return "safe" end })
  ctx.commands:register("secret", { local_only = true, run = function() mare.g.ran = true end })
  ctx.commands:register("lua", { local_only = true, run = function() mare.g.ran_lua = true end })
  ctx.commands:register("secret-alias", { alias_of = "secret" })
  -- 3-hop alias with intermediate local_only node must still be rejected over RPC.
  ctx.commands:register("secret-hop2", { local_only = true, alias_of = "safe-target" })
  ctx.commands:register("secret-hop1", { alias_of = "secret-hop2" })
end }"#,
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut c = RpcClient::new(std::io::BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call_raw("initialize", json!({}), |_| json!(null));
    for line in ["/secret", "/lua mare.g.x = 1", "/secret-alias", "/secret-hop1", "/lua\t1"] {
        let r = c.call_raw("commands.run", json!({ "line": line }), |_| json!(null));
        assert_eq!(r["error"]["data"]["code"], "commands.local_only", "{line}: {r}");
        assert!(
            r["error"]["message"].as_str().unwrap_or("").contains("only available in the terminal UI"),
            "{line}: {r}"
        );
    }
    let leading_ws = c.call_raw("commands.run", json!({ "line": " /lua" }), |_| json!(null));
    assert_eq!(leading_ws["error"]["data"]["code"], "invalid_arguments", "{leading_ws}");
    let upper = c.call_raw("commands.run", json!({ "line": "/LUA" }), |_| json!(null));
    assert_eq!(upper["error"]["data"]["code"], "commands.unknown_command", "{upper}");
    let check =
        c.call_raw("commands.register", json!({ "name": "probe-check", "callbacks": ["run"] }), |_| json!(null));
    assert_eq!(check["error"]["data"]["code"], "unsupported", "capabilities.callbacks required: {check}");
    c.call_raw("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[tokio::test]
async fn mare_init_keeps_a_luarc_the_user_changed() {
    local(async {
        let env = TestEnv::new().await;
        let luarc = env.config_dir().join(".luarc.json");
        let out = mare_plugin::runtime::init().unwrap().join("\n");
        assert!(out.contains("wrote") && luarc.exists(), "{out}");
        assert!(mare_plugin::runtime::init().unwrap().join("\n").contains("wrote"), "still mare's own: refreshed");
        std::fs::write(&luarc, "{ \"mine\": true }\n").unwrap();
        let out = mare_plugin::runtime::init().unwrap().join("\n");
        assert!(out.contains("kept") && out.contains(".luarc.json"), "{out}");
        assert_eq!(std::fs::read_to_string(&luarc).unwrap(), "{ \"mine\": true }\n");
    })
    .await
}
