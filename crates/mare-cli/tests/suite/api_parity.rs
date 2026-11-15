//! API parity (SPEC 5.8.1 part four), run by `just accept`: the declared surfaces and the running
//! one agree. Contracts ↔ `mare rpc schema` ↔ the runtime catalog; no RPC domain method outside a
//! contract except the explicit lists below; every contract has a built-in provider; contract
//! methods ↔ LuaLS service types; hand-written primitive types ↔ the functions that exist.
//! The exemption lists only shrink: each entry names why it exists and what removes it.
use crate::common::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

fn preset() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../mare-plugin/preset")
}

fn lua_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            lua_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "lua") {
            out.push(path);
        }
    }
}

fn read_all(dir: &str) -> Vec<(std::path::PathBuf, String)> {
    let mut files = vec![];
    lua_files(&preset().join(dir), &mut files);
    files.into_iter().map(|path| (path.clone(), std::fs::read_to_string(path).unwrap())).collect()
}

/// The built-in contracts, parsed by the kernel's own parser.
fn contracts() -> BTreeMap<String, mare_kernel::ServiceContract> {
    let lua = mlua::Lua::new();
    let value: mlua::Value = lua.load(mare_plugin::service_contracts_lua().as_ref()).eval().unwrap();
    mare_kernel::contracts::parse_contracts(&lua, value).unwrap()
}

fn rpc_schema() -> Value {
    let out = std::process::Command::new(mare_bin()).args(["rpc", "schema"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The RPC methods derived from contracts, by name.
fn derived() -> BTreeMap<String, Value> {
    let lua = mlua::Lua::new();
    let value: mlua::Value = lua.load(mare_plugin::service_contracts_lua().as_ref()).eval().unwrap();
    mare_kernel::contracts::rpc_methods(&lua, value).unwrap()
}

#[tokio::test]
async fn contracts_match_the_rpc_schema_and_the_runtime_catalog() {
    let schema = rpc_schema();
    let methods = schema["methods"].as_object().unwrap();
    for (name, entry) in derived() {
        let listed =
            methods.get(&name).unwrap_or_else(|| panic!("contract method `{name}` is missing from mare rpc schema"));
        assert_eq!(listed["params"], entry["params"], "{name} params");
        assert_eq!(listed["result"], entry["result"], "{name} result");
    }
    // the running catalog (services.list) is the same contract: same methods, same schemas
    local(async {
        let env = TestEnv::new().await;
        let host = env.host().faux(json!([])).build().await;
        let contracts = contracts();
        for service in host.kernel.service_exports() {
            let name = service["name"].as_str().unwrap();
            let Some(contract) = contracts.get(name) else { continue };
            for (method, spec) in service["methods"].as_object().unwrap() {
                let declared = contract
                    .methods
                    .get(method)
                    .unwrap_or_else(|| panic!("{name}.{method} is listed but not in its contract"));
                assert!(declared.remote(), "{name}.{method} is listed but not remote");
                assert_eq!(spec["parameters"], declared.wire_params(), "{name}.{method} parameters");
                assert_eq!(spec["result"], declared.result, "{name}.{method} result");
            }
            for (method, declared) in contract.methods.iter().filter(|(_, spec)| spec.remote() && !spec.optional) {
                assert!(
                    service["methods"].get(method).is_some(),
                    "{name}.{method} is a required remote method but not listed"
                );
                let _ = declared;
            }
        }
        host.shutdown().await;
    })
    .await
}

/// The protocol layer (SPEC 5.8.1 part one): these stay Rust types in mare-protocol.
const PROTOCOL_LAYER: &[&str] = &[
    "initialize",
    "shutdown",
    "events.subscribe",
    "services.list",
    "services.call",
    "services.register",
    "services.unregister",
    "registrations.release",
    "peer.info",
    "peer.message",
    "peer.notify_when_idle",
    "peer.idle_subscribe",
    "peer.idle_unsubscribe",
    "options.get",
    "options.set",
    "config.describe",
    "flags.list",
    "flags.get",
    "state.snapshot",
    "state.compare_exchange",
];

/// Domain methods that still have their own RPC code. Each leaves this list when its domain
/// moves to a contract: tools, commands, providers, web, message, markdown and entry with the
/// unified registration model (API5); the rest with API6. Nothing may be added here.
const AWAITING_CONTRACT: &[&str] = &[
    "abort",
    "agent.cancel",
    "agent.get",
    "agent.list",
    "agent.spawn",
    "agent.steer",
    "agent.wait",
    "command.run",
    "commands.list",
    "commands.register",
    "commands.unregister",
    "compact",
    "entry.renderer",
    "follow_up",
    "fs.list",
    "fs.read",
    "fs.stat",
    "fs.unwatch",
    "fs.watch",
    "fs.write",
    "hooks.subscribe",
    "hooks.unsubscribe",
    "jobs.background",
    "jobs.kill",
    "jobs.list",
    "jobs.read",
    "markdown.register_transform",
    "markdown.transform",
    "mcp.connect",
    "mcp.get",
    "mcp.list",
    "mcp.prompts",
    "mcp.read",
    "mcp.reconnect",
    "mcp.resources",
    "mcp.servers",
    "message.append",
    "message.register_type",
    "message.types",
    "models.list",
    "output.backends",
    "output.read",
    "output.readBytes",
    "output.release",
    "output.spill",
    "output.spillBytes",
    "packages.dirs",
    "packages.install",
    "packages.remove",
    "packages.status",
    "packages.update",
    "peer.client_close",
    "peer.client_connect",
    "peer.client_info",
    "peer.client_list",
    "peer.client_send",
    "peer.client_status",
    "peer.client_wait_idle",
    "peer.client_wait_message",
    "process.kill",
    "process.resize",
    "process.spawn",
    "process.write",
    "prompt",
    "prompt.try",
    "providers.register",
    "providers.unregister",
    "query.call",
    "query.providers",
    "realtime.append",
    "realtime.start",
    "realtime.stop",
    "sandbox.cancel",
    "sandbox.catalog",
    "sandbox.list",
    "sandbox.reset",
    "sandbox.run",
    "sandbox.start",
    "sandbox.status",
    "sandbox.wait",
    "session.archive",
    "session.delete",
    "session.entries",
    "session.fork",
    "session.label",
    "session.list",
    "session.messages",
    "session.new",
    "session.read_event",
    "session.record",
    "session.records",
    "session.rename",
    "session.resume",
    "session.rewind",
    "session.search_events",
    "session.search_sessions",
    "session.trace_event",
    "session.trace_session",
    "session.transition",
    "session.unarchive",
    "state.get",
    "status.get",
    "steer",
    "terminal.close",
    "terminal.list",
    "terminal.open",
    "terminal.read",
    "terminal.resize",
    "terminal.send",
    "terminal.signal",
    "tools.register",
    "tools.unregister",
    "ui.markdown.cancel",
    "ui.markdown.present",
    "ui.markdown.presenters",
    "ui.markdown.release",
    "ui.markdown.snapshot",
    "ui.select.highlight",
    "web.fetch",
    "web.providers",
    "web.register",
    "web.search",
    "web.selection",
    "web.unregister",
];

#[test]
fn rpc_has_no_domain_methods_outside_contracts() {
    let schema = rpc_schema();
    let derived = derived();
    let protocol: BTreeSet<&str> = PROTOCOL_LAYER.iter().chain(AWAITING_CONTRACT).copied().collect();
    let methods: BTreeSet<String> = schema["methods"].as_object().unwrap().keys().cloned().collect();
    for method in &methods {
        assert!(
            derived.contains_key(method) || protocol.contains(method.as_str()),
            "`{method}` is an RPC method outside any contract and outside the protocol layer"
        );
    }
    for listed in &protocol {
        assert!(methods.contains(*listed), "`{listed}` is listed but no longer an RPC method: drop it from the list");
    }
    // a migrated domain has no hand-written RPC left beside its contract
    for (service, contract) in contracts().iter().filter(|(_, c)| !c.methods.is_empty()) {
        for method in &protocol {
            assert!(
                method.split('.').next() != Some(service.as_str()),
                "`{method}` is hand-written RPC of `{service}`, which has a contract"
            );
        }
        let _ = contract;
    }
}

/// What the provider check finds in `host`: contracts without a provider, and contract problems
/// (a provider that does not implement its contract is refused and reported).
fn provider_problems(host: &mare_host::Host) -> Vec<String> {
    let mut problems: Vec<String> = contracts()
        .keys()
        .filter(|name| host.kernel.service(name).is_none())
        .map(|name| format!("no built-in provider for `{name}`"))
        .collect();
    problems.extend(host.kernel.problems().into_iter().filter(|p| p.contains("service contract")));
    problems
}

/// Every contract has a built-in provider that implements it, in a host with every built-in
/// on (the test default turns the permissions plugin off; here it is on).
#[tokio::test]
async fn builtin_providers_implement_every_contract() {
    local(async {
        let env = TestEnv::new().await;
        let host = env
            .host()
            .faux(json!([]))
            .config(json!({ "model": "faux/echo", "plugins": { "permissions": { "enabled": true } } }))
            .build()
            .await;
        let problems = provider_problems(&host);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(host.kernel.service("permissions").is_some(), "the permissions provider was checked");
        host.shutdown().await;
    })
    .await
}

/// Counter-test: a provider missing a required contract method makes the same check fail.
#[tokio::test]
async fn a_provider_missing_a_required_method_fails_the_provider_check() {
    local(async {
        let env = TestEnv::new().await;
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        assert!(provider_problems(&host).iter().all(|p| !p.contains("usage")));
        // a usage provider without `get` (required) is refused and reported
        let refused: bool = eval(&host, "return not pcall(C.provide, C, 'usage', { totals = function() end })").await;
        assert!(refused);
        let problems = provider_problems(&host);
        assert!(problems.iter().any(|p| p.contains("usage") && p.contains("requires method")), "{problems:?}");
        host.shutdown().await;
    })
    .await
}

/// `---@class C` directly followed (after its own `---` lines) by `local X = {}`, and the
/// `function X:method(` declared on that local.
fn luals_methods(dir: &str) -> BTreeMap<String, BTreeSet<String>> {
    let class = regex::Regex::new(r"^---@class ([\w.]+)").unwrap();
    let local = regex::Regex::new(r"^local (\w+) = \{\}").unwrap();
    let method = regex::Regex::new(r"^function (\w+):(\w+)\(").unwrap();
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (_, text) in read_all(dir) {
        let (mut pending, mut locals) = (None::<String>, BTreeMap::<String, String>::new());
        for line in text.lines() {
            if let Some(c) = class.captures(line) {
                pending = Some(c[1].to_owned());
            } else if let Some(c) = local.captures(line) {
                if let Some(class) = pending.take() {
                    locals.insert(c[1].to_owned(), class);
                }
            } else if !line.starts_with("---") {
                pending = None;
            }
            if let Some(c) = method.captures(line)
                && let Some(class) = locals.get(&c[1])
            {
                out.entry(class.clone()).or_default().insert(c[2].to_owned());
            }
        }
    }
    out
}

/// Internal (spi) classes by the public class they extend: `---@class mare.LlmSpi : mare.LlmService`.
fn internal_by_public() -> BTreeMap<String, BTreeSet<String>> {
    let extends = regex::Regex::new(r"(?m)^---@class ([\w.]+)\s*:\s*([\w.]+)").unwrap();
    let methods = luals_methods("types-internal");
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (_, text) in read_all("types-internal") {
        for c in extends.captures_iter(&text) {
            out.entry(c[2].to_owned()).or_default().extend(methods.get(&c[1]).cloned().unwrap_or_default());
        }
    }
    out
}

/// Per service, never pooled: a service's spi methods must be declared on an internal class that
/// extends that service's own public class, so another service's same-named method cannot hide a
/// missing declaration.
fn luals_problems(
    contracts: &BTreeMap<String, mare_kernel::ServiceContract>,
    classes: &BTreeMap<String, String>,
    public: &BTreeMap<String, BTreeSet<String>>,
    internal: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<String> {
    use mare_kernel::contracts::Expose;
    let mut problems = vec![];
    for (service, contract) in contracts.iter().filter(|(_, c)| !c.methods.is_empty()) {
        let Some(class) = classes.get(service) else {
            problems.push(format!("ctx.lua has no field for service `{service}`"));
            continue;
        };
        let declared = public.get(class).cloned().unwrap_or_default();
        let spi = internal.get(class).cloned().unwrap_or_default();
        for (method, spec) in &contract.methods {
            match spec.expose {
                Expose::Remote => {}
                Expose::Spi if !spi.contains(method) => problems
                    .push(format!("{service}.{method} (spi) is not declared on an internal class extending {class}")),
                Expose::Spi if declared.contains(method) => {
                    problems.push(format!("{service}.{method} (spi) is in the public {class}"))
                }
                Expose::Spi => {}
                _ if !declared.contains(method) => {
                    problems.push(format!("{service}.{method} is not declared on {class}"))
                }
                _ => {}
            }
        }
        for method in &declared {
            if !contract.methods.contains_key(method) {
                problems.push(format!("{class}:{method} is declared but not in the `{service}` contract"));
            }
        }
    }
    problems
}

#[test]
fn contract_methods_and_luals_service_types_agree() {
    let ctx = std::fs::read_to_string(preset().join("types/mare/services/ctx.lua")).unwrap();
    let field = regex::Regex::new(r"(?m)^---@field ([\w-]+) ([\w.]+)").unwrap();
    let classes: BTreeMap<String, String> =
        field.captures_iter(&ctx).map(|c| (c[1].to_owned(), c[2].to_owned())).collect();
    let problems = luals_problems(&contracts(), &classes, &luals_methods("types"), &internal_by_public());
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Counter-test: two services with a same-named spi method; dropping one service's declaration
/// must fail even though the other service still declares the name.
#[test]
fn a_same_named_spi_method_of_another_service_does_not_hide_a_missing_declaration() {
    let lua = mlua::Lua::new();
    let value: mlua::Value = lua
        .load("return { a = { methods = { snap = { expose = 'spi' } } }, b = { methods = { snap = { expose = 'spi' } } } }")
        .eval()
        .unwrap();
    let contracts = mare_kernel::contracts::parse_contracts(&lua, value).unwrap();
    let classes: BTreeMap<String, String> = [("a".into(), "A".into()), ("b".into(), "B".into())].into_iter().collect();
    let both: BTreeMap<String, BTreeSet<String>> =
        [("A".into(), ["snap".into()].into()), ("B".into(), ["snap".into()].into())].into_iter().collect();
    assert!(luals_problems(&contracts, &classes, &BTreeMap::new(), &both).is_empty());
    let only_b: BTreeMap<String, BTreeSet<String>> = [("B".into(), ["snap".into()].into())].into_iter().collect();
    let problems = luals_problems(&contracts, &classes, &BTreeMap::new(), &only_b);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].starts_with("a.snap (spi)"), "{problems:?}");
}

/// `ui` is `mare.ui`: one name for both spellings.
fn normalize(name: &str) -> String {
    name.strip_prefix("mare.ui.").map(|rest| format!("ui.{rest}")).unwrap_or_else(|| name.to_owned())
}

/// Functions the hand-written primitive types declare: `function mare.x.y(`, `function ui.Y:z(`.
fn declared_primitives() -> BTreeSet<String> {
    let re = regex::Regex::new(r"(?m)^function ((?:mare|ui)(?:[.:][A-Za-z_][A-Za-z0-9_]*)+)\s*\(").unwrap();
    read_all("types")
        .iter()
        .flat_map(|(_, text)| re.captures_iter(text).map(|c| normalize(&c[1].replace(':', "."))).collect::<Vec<_>>())
        .collect()
}

/// Declared primitives that do not exist in a plugin's runtime, and why.
const NOT_IN_PLUGIN_RUNTIME: &[(&str, &str)] = &[
    // underscore names in the public types break SPEC 5.8.1; they go with the API6 renames
    ("mare._reload_version", "underscore name in public types (API6)"),
    ("mare._request_lease", "underscore name in public types (API6)"),
    ("mare._where", "underscore name in public types (API6)"),
    // installed by the host's approval path when an agent runs tools
    ("mare.agent.permission_commit", "installed by the host approval path"),
    ("mare.agent.permission_lift", "installed by the host approval path"),
    ("mare.agent.rule_lift", "installed by the host approval path"),
    // installed when a frontend is attached
    ("ui.confirm", "installed with a frontend"),
    ("ui.input", "installed with a frontend"),
    ("ui.select", "installed with a frontend"),
];

/// Declared primitives that exist only while init.lua runs (checked there below).
const CONFIG_ONLY: &[&str] = &[
    "mare.builtins.disable",
    "mare.builtins.enable",
    "mare.command.alias",
    "mare.model",
    "mare.params",
    "mare.prompt.remove",
    "mare.prompt.section",
    "mare.provider",
    "mare.status.hook",
    "mare.tool.command",
    "mare.tool.describe",
    "mare.tools.disable",
];

/// Runtime functions without a type, and why.
const UNTYPED_RUNTIME: &[(&str, &str)] = &[
    // the io/os wrappers' path checks inside tool calls; to be made private (API6)
    ("mare.exec.check_process_path", "internal helper of the sandboxed io wrappers (API6: private)"),
    ("mare.exec.reject_nul_path", "internal helper of the sandboxed io wrappers (API6: private)"),
];

#[tokio::test]
async fn primitive_types_match_the_runtime_both_ways() {
    local(async {
        let env = TestEnv::new().await;
        // the init.lua-only functions exist where they are documented to
        let checks: String = CONFIG_ONLY
            .iter()
            .map(|name| format!("assert(type({name}) == 'function', '{name} is not a function in init.lua')\n"))
            .collect();
        std::fs::create_dir_all(env.home.path().join("config")).unwrap();
        std::fs::write(env.home.path().join("config/init.lua"), checks).unwrap();
        let host = env.host().faux(json!([])).build().await;
        let config_errors: Vec<_> = host.kernel.problems().into_iter().filter(|p| p.contains("init.lua")).collect();
        assert!(config_errors.is_empty(), "{config_errors:?}");
        let runtime: String = eval(
            &host,
            r#"
            local out, seen = {}, {}
            local function walk(prefix, t, depth)
                if seen[t] or depth > 4 then return end
                seen[t] = true
                for k, v in pairs(t) do
                    if type(k) == "string" and not k:match("^_") then
                        local name = prefix .. "." .. k
                        if type(v) == "function" then out[#out + 1] = name
                        elseif type(v) == "table" then walk(name, v, depth + 1) end
                    end
                end
            end
            walk("mare", mare, 1)
            walk("ui", ui, 1)
            table.sort(out)
            return table.concat(out, "\n")
        "#,
        )
        .await;
        let runtime: BTreeSet<String> = runtime.lines().map(normalize).collect();
        let declared = declared_primitives();
        let absent: BTreeSet<&str> =
            NOT_IN_PLUGIN_RUNTIME.iter().map(|(n, _)| *n).chain(CONFIG_ONLY.iter().copied()).collect();
        let untyped: BTreeSet<&str> = UNTYPED_RUNTIME.iter().map(|(n, _)| *n).collect();
        let lies: Vec<_> = declared.iter().filter(|n| !runtime.contains(*n) && !absent.contains(n.as_str())).collect();
        let hidden: Vec<_> =
            runtime.iter().filter(|n| !declared.contains(*n) && !untyped.contains(n.as_str())).collect();
        assert!(lies.is_empty(), "typed but not in the runtime: {lies:?}");
        assert!(hidden.is_empty(), "public at runtime but untyped: {hidden:?}");
        // the exemptions stay true: they shrink, never rot
        for name in &absent {
            assert!(declared.contains(*name), "exemption `{name}` is no longer declared: drop it");
        }
        for name in &untyped {
            assert!(runtime.contains(*name), "exemption `{name}` no longer exists: drop it");
        }
        host.shutdown().await;
    })
    .await
}
