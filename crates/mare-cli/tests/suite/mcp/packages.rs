//! `mcp.json` at the root of an installed package: precedence against the user's own
//! configuration, name conflicts between packages, where its servers run, and withdrawal.

use super::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A local package whose `mcp.json` defines `servers`; its root directory.
fn package(env: &TestEnv, name: &str, servers: Value) -> PathBuf {
    let dir = env.home.path().join("packages-src").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mcp.json"), json!({ "mcpServers": servers }).to_string()).unwrap();
    dir
}

fn packages(rows: &[(&str, &Path)]) -> Value {
    let rows: Vec<Value> = rows.iter().map(|(name, dir)| json!({ "name": name, "dir": dir })).collect();
    json!({ "packages": rows })
}

/// A fake server that logs to `log` in its working directory and gets `ROOT` = the package root
/// variable, dumping its environment to `dump` (relative too).
fn probe(log: &str, dump: &str) -> Value {
    json!({
        "command": fake_mcp_bin(),
        "args": ["scripted", json!({ "log": log, "env_dump": dump }).to_string()],
        "env": { "ROOT": "${MARE_PACKAGE_ROOT}" },
    })
}

async fn list(h: &Arc<mare_host::Host>) -> Value {
    global(h, "M", h.service_table("mcp").unwrap());
    serde_json::from_str(&eval::<String>(h, "return mare.json.encode(M:list_servers())").await).unwrap()
}

fn row<'a>(listed: &'a Value, name: &str) -> &'a Value {
    listed["data"].as_array().unwrap().iter().find(|r| r["name"] == name).unwrap_or(&Value::Null)
}

/// Waits for the environment dump of [`probe`]; its `ROOT`.
async fn dumped_root(dump: &Path) -> String {
    wait_until(WAIT_SECS, &format!("the server's dump {}", dump.display()), || async {
        std::fs::read_to_string(dump).is_ok_and(|s| s.ends_with('}'))
    })
    .await;
    let env: Value = serde_json::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap();
    env["ROOT"].as_str().unwrap_or_default().to_string()
}

fn slashed(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// The user's `mcp.json` wins over a package: an entry without `command` only adjusts the
/// package's server, which still runs in its package with `${MARE_PACKAGE_ROOT}` expanded; an
/// entry with `command` replaces it and is an ordinary user server. Ports Codex
/// core-plugins/src/loader_tests.rs:55 and codex-mcp/src/catalog_tests.rs:557 (config beats
/// plugins).
#[tokio::test]
async fn user_config_overlays_or_replaces_a_package_server() {
    local(async {
        let env = TestEnv::new().await;
        let dir = package(
            &env,
            "tools",
            json!({ "overlaid": probe("overlaid.log", "overlaid.json"), "replaced": probe("pkg.log", "pkg.json") }),
        );
        std::fs::create_dir_all(env.config_dir()).unwrap();
        let replacement = with(probe("replaced.log", "replaced.json"), json!({ "tier": "direct" }));
        std::fs::write(
            env.config_dir().join("mcp.json"),
            json!({ "mcpServers": { "overlaid": { "tier": "direct" }, "replaced": replacement } }).to_string(),
        )
        .unwrap();
        let cfg = packages(&[("acme/tools", &dir)]);
        let h = env.host().builtins(&["mcp"]).config(cfg).user_plugins().no_session().build().await;

        // `direct` (set by the overlay) starts the server by itself, in the package root
        assert_eq!(dumped_root(&dir.join("overlaid.json")).await, slashed(&dir));
        assert_eq!(dumped_root(&env.cwd.join("replaced.json")).await, "", "a user server has no package root");
        assert!(!dir.join("pkg.log").exists(), "the replaced definition must not start");
        let listed = list(&h).await;
        let (overlaid, replaced) = (row(&listed, "overlaid"), row(&listed, "replaced"));
        assert_eq!(
            (&overlaid["source"], &overlaid["package"], &overlaid["tier"]),
            (&json!("user"), &json!("acme/tools"), &json!("direct"))
        );
        assert_eq!((&replaced["source"], &replaced["package"]), (&json!("user"), &Value::Null));
        assert_eq!(replaced["missing"], json!(["MARE_PACKAGE_ROOT"]));
        assert_eq!(listed["errors"], json!([]));
        h.shutdown().await;
    })
    .await
}

/// A package server's relative `cwd` is relative to the package, and it needs no approval even
/// in an untrusted project. A project file cannot learn the package's path.
#[tokio::test]
async fn package_server_cwd_is_inside_the_package() {
    local(async {
        let env = TestEnv::new().await;
        let entry = with(probe("srv.log", "srv.json"), json!({ "cwd": "srv", "tier": "direct" }));
        let dir = package(&env, "tools", json!({ "tools": entry }));
        std::fs::create_dir_all(dir.join("srv")).unwrap();
        let project = probe("project.log", "project.json");
        std::fs::write(env.cwd.join(".mcp.json"), json!({ "mcpServers": { "project": project } }).to_string()).unwrap();
        let host = |trusted: bool, args: Value| {
            let cfg = packages(&[("acme/tools", &dir)]);
            env.host().builtins(&["mcp"]).config(cfg).user_plugins().project_trusted(trusted).args(args)
        };
        let h = host(false, json!({ "no_session": true })).build().await;
        assert_eq!(dumped_root(&dir.join("srv/srv.json")).await, slashed(&dir));
        assert_eq!(row(&list(&h).await, "tools")["source"], "package");
        h.shutdown().await;

        let h = host(true, json!({ "no_session": true, "approve_mcps": true })).build().await;
        let listed = list(&h).await;
        assert_eq!(row(&listed, "project")["missing"], json!(["MARE_PACKAGE_ROOT"]), "{listed}");
        h.shutdown().await;
    })
    .await
}

/// Two packages defining one name: the first in load order wins and the other is reported; an
/// invalid entry is reported too, and neither stops the rest of its file. Ports Codex
/// core-plugins/src/loader_tests.rs:55 (first plugin wins) and
/// codex-mcp/src/plugin_config_tests.rs:210 (siblings of an invalid server).
#[tokio::test]
async fn package_name_conflict_and_invalid_entry_keep_the_siblings() {
    local(async {
        let env = TestEnv::new().await;
        let first = package(&env, "first", json!({ "shared": { "command": "first-server" } }));
        let second = package(
            &env,
            "second",
            json!({ "broken": "not an object", "shared": { "command": "second-server" }, "sibling": { "command": "x" } }),
        );
        // the user's and the project's packages: `first` is used by both, which is no conflict
        std::fs::create_dir_all(env.cwd.join(".mare")).unwrap();
        std::fs::write(env.cwd.join(".mare/init.lua"), "").unwrap();
        let cfg = json!({ "packages": [
            { "name": "acme/first", "dir": first, "lock_scope": "user" },
            { "name": "acme/first", "dir": first, "lock_scope": "project" },
            { "name": "acme/second", "dir": second },
        ] });
        let host = env.host().builtins(&["mcp"]).config(cfg).user_plugins().project_trusted(true).no_session();
        let h = host.build().await;
        assert_eq!(eval::<i64>(&h, "return #mare.plugins.dirs()").await, 3, "one row per scope");
        let listed = list(&h).await;
        assert_eq!(row(&listed, "shared")["package"], "acme/first");
        assert!(row(&listed, "shared")["target"].as_str().unwrap().contains("first-server"), "{listed}");
        assert_eq!(row(&listed, "sibling")["package"], "acme/second");
        let file = format!("{}/mcp.json", slashed(&second));
        assert_eq!(
            listed["errors"],
            json!([
                format!("{file}: server broken is not an object"),
                format!("{file}: server shared is already defined by package acme/first; skipped"),
            ])
        );
        h.shutdown().await;
    })
    .await
}

/// Removing a package and reloading withdraws its running server and tools (dim
/// dim-app-server/src/plugin_manager/tests.rs:95-160, the withdraw half); `--clean` never loads
/// them.
#[tokio::test]
async fn package_servers_go_with_the_package() {
    local(async {
        let env = TestEnv::new().await;
        let dir =
            package(&env, "tools", json!({ "tools": with(probe("s.log", "s.json"), json!({ "tier": "direct" })) }));
        std::fs::create_dir_all(env.config_dir()).unwrap();
        let init = env.config_dir().join("init.lua");
        std::fs::write(&init, format!("mare.plugins.add {{ {{ dir = {:?}, name = 'acme/tools' }} }}", slashed(&dir)))
            .unwrap();

        let mut clean = env.host().user_config(false).no_session();
        clean.opts.no_user_plugins = true;
        let h = clean.build().await;
        assert_eq!(row(&list(&h).await, "tools"), &Value::Null, "--clean");
        h.shutdown().await;

        let h = env.host().user_config(false).no_session().build().await;
        expose(&h);
        let has_tool = "return T:get('mcp__tools__echo') ~= nil";
        wait_until(WAIT_SECS, "the package server's tool", || async { eval::<bool>(&h, has_tool).await }).await;
        std::fs::write(&init, "").unwrap();
        h.reload_all().await.unwrap();
        expose(&h);
        assert_eq!(list(&h).await["data"], json!([]));
        assert!(!eval::<bool>(&h, has_tool).await);
        h.shutdown().await;
    })
    .await
}
