//! API parity (SPEC 5.8.1 part four), run by `just accept`: the declared surfaces and the running
//! one agree. Contracts ↔ `mare rpc schema` ↔ the runtime catalog; no RPC domain method outside a
//! contract except the explicit lists below; every contract has a built-in provider; contract
//! methods ↔ LuaLS service types; hand-written primitive types ↔ the functions that exist.
//! The exemption lists only shrink: each entry names why it exists and what removes it.
use crate::common::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// Like dsh's profile reconciliation test, preserve explicit settings and repeated selections:
/// deepseek-harness/packages/boot/app-boot/tests/profile-plugins.spec.ts:86-116.
#[tokio::test]
async fn minimal_test_profile_excludes_non_minimal_builtins_until_enabled() {
    local(async {
        let env = TestEnv::new().await;
        eprintln!("test TMPDIR={:?}", std::env::var_os("TMPDIR"));
        let minimal = env.host().no_session().build().await;
        assert!(minimal.service_table("compact").is_none(), "minimal profile must omit compact");
        assert!(minimal.service_table("pkg").is_none(), "minimal profile must omit pkg");
        minimal.shutdown().await;

        let selective = env
            .host()
            .config(json!({ "plugins": { "compact": { "enabled": false, "auto": false } } }))
            .builtins(&["compact"])
            .builtins(&[])
            .builtins(&["compact"]);
        assert_eq!(selective.opts.config["plugins"]["compact"], json!({ "enabled": true, "auto": false }));
        let selective = selective.no_session().build().await;
        assert!(selective.service_table("compact").is_some(), "opt-in must load compact");
        assert!(selective.service_table("pkg").is_none(), "opt-in must leave pkg disabled");
        selective.shutdown().await;

        let full = env.host().all_builtins().no_session().build().await;
        assert!(full.service_table("compact").is_some(), "all builtins must load compact");
        assert!(full.service_table("pkg").is_some(), "all builtins must load pkg");
        assert!(
            !full.kernel.plugin_status().iter().any(|(name, _, active)| name == "permissions" && *active),
            "all builtins must preserve the explicit permissions disable"
        );
        full.shutdown().await;

        let explicit = env
            .host()
            .builtins(&["compact"])
            .config(json!({ "plugins": { "pkg": { "enabled": false, "watch_ms": 0 } } }))
            .all_builtins()
            .all_builtins();
        assert!(explicit.opts.config["plugins"].get("preset").is_none());
        assert_eq!(explicit.opts.config["plugins"]["compact"]["enabled"], json!(true));
        assert_eq!(explicit.opts.config["plugins"]["pkg"], json!({ "enabled": false, "watch_ms": 0 }));
        assert_eq!(explicit.opts.config["plugins"]["permissions"]["enabled"], json!(false));

        let disabled = env
            .host()
            .builtins(&["compact"])
            .config(json!({ "plugins": { "compact": { "enabled": false } } }))
            .all_builtins()
            .no_session()
            .build()
            .await;
        assert!(disabled.service_table("compact").is_none(), "later explicit false must win");
        assert!(disabled.service_table("pkg").is_some(), "all builtins must still load other plugins");
        disabled.shutdown().await;

        let reset = env.host().builtins(&["compact"]).user_config(false);
        assert_eq!(reset.opts.config, json!({}), "user_config clears previous opt-ins and defaults");
        let after_reset = reset
            .config(json!({ "model": "faux/echo", "plugins": { "preset": "minimal", "permissions": { "enabled": false } } }))
            .builtins(&["compact"])
            .no_session()
            .build()
            .await;
        assert!(after_reset.service_table("compact").is_some(), "opt-in after user_config must work");
        assert!(after_reset.service_table("pkg").is_none(), "the new preset still excludes pkg");
        after_reset.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn test_builtin_selection_rejects_non_object_config_and_keeps_empty_selection() {
    let env = TestEnv::new().await;
    let config = json!({ "plugins": [] });
    assert_eq!(env.host().config(config.clone()).builtins(&[]).opts.config["plugins"], config["plugins"]);
    for (config, all) in [
        (json!({ "plugins": [] }), false),
        (json!({ "plugins": { "compact": false } }), false),
        (json!({ "plugins": [] }), true),
        (json!(null), false),
        (json!(null), true),
    ] {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let builder = env.host().config(config);
            if all { builder.all_builtins() } else { builder.builtins(&["compact"]) }
        }));
        assert!(result.is_err(), "non-object test plugin config must panic");
    }
}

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

#[test]
fn theme_preview_contract_accepts_theme_and_rejects_name() {
    let contracts = contracts();
    let preview = &contracts["theme"].methods["preview"];
    let schema = mare_shared::schema::Schema::compile_contract(preview.wire_params()).unwrap();
    assert!(schema.validate(&json!({ "theme": "dark" })).is_ok());
    assert!(schema.validate(&json!({ "name": "dark" })).is_err());
    assert!(schema.validate(&json!({ "theme": "dark", "name": "dark" })).is_err());
}

#[test]
fn session_pages_and_items_use_the_single_contract_shape() {
    let contracts = contracts();
    let methods = &contracts["session"].methods;
    for name in ["list", "list_items", "list_records", "search", "search_items"] {
        let params = mare_shared::schema::Schema::compile_contract(methods[name].params.clone()).unwrap();
        let result = mare_shared::schema::Schema::compile_contract_value(methods[name].result.clone()).unwrap();
        let mut args = json!({ "cursor": "opaque", "limit": 1 });
        if name == "list_records" {
            args["kind"] = json!("note");
        }
        if name == "search_items" {
            args["session_id"] = json!("s1");
        }
        assert!(params.validate(&args).is_ok(), "{name}");
        args["limit"] = json!(0);
        assert!(params.validate(&args).is_err(), "{name} accepts limit 0");
        let page = if name.starts_with("search") {
            json!({ "data": [], "generation": "g", "incomplete": false })
        } else {
            json!({ "data": [] })
        };
        assert!(result.validate(&page).is_ok(), "{name}");
        let mut old = page.clone();
        old["hits"] = json!([]);
        assert!(result.validate(&old).is_err(), "{name} accepts old hits");
        old = page;
        old["cursor"] = json!("old");
        assert!(result.validate(&old).is_err(), "{name} accepts old output cursor");
    }
    let get = mare_shared::schema::Schema::compile_contract(methods["get_item"].params.clone()).unwrap();
    assert!(get.validate(&json!({ "session_id": "s1", "item_id": "i1" })).is_ok());
    assert!(get.validate(&json!({ "item_id": "i1" })).is_err());
    assert!(get.validate(&json!({ "session_id": "s1", "event_id": "e1" })).is_err());
    let record = mare_shared::schema::Schema::compile_contract_value(methods["add_record"].result.clone()).unwrap();
    assert!(record.validate(&json!({ "record_id": "r1", "durable": true })).is_ok());
    assert!(record.validate(&json!({ "item_id": "r1", "durable": true })).is_err());
}

fn rpc_schema() -> Value {
    let out = mare_cmd().args(["rpc", "schema"]).run_output();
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
        let host = env.host().all_builtins().faux(json!([])).build().await;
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
    "events.list",
    "events.subscribe",
    "services.list",
    "services.register",
    "registrations.release",
    "peer.info",
    "peer.message",
    "options.get",
    "options.set",
    "config.describe",
    "flags.list",
    "flags.get",
    "state.snapshot",
    "state.compare_exchange",
    "workspace.get",
    "workspace.set_trust",
    // Connection-scoped UI lease/takeover primitives (SPEC §6.9 / C9-4..5).
    "ui.attach",
    "ui.detach",
];

/// Domain methods that still have their own RPC code. Each leaves this list when its domain
/// moves to a contract: tools, commands, providers, web, message, markdown and entry with the
/// unified registration model (API5); the rest with API6. Nothing may be added here.
const AWAITING_CONTRACT: &[&str] =
    &["models.list", "providers.register", "state.get", "tools.register", "ui.select.highlight"];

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
    for (service, contract) in contracts().iter().filter(|(_, c)| c.full) {
        for method in &protocol {
            if matches!(*method, "ui.select.highlight" | "ui.attach" | "ui.detach") {
                continue;
            }
            assert!(
                method.split('.').next() != Some(service.as_str()),
                "`{method}` is hand-written RPC of `{service}`, which has a contract"
            );
        }
        let _ = contract;
    }

    // P4c guards (api-unification §2.1 & §2.8): single generic reverse callback, single release
    // method returning {}, and no legacy OkResult / domain unregister / services.call surfaces.
    for removed_method in [
        "services.call",
        "services.unregister",
        "providers.unregister",
        "tools.unregister",
        "web.unregister",
        "fs.unwatch",
        "peer.idle_subscribe",
        "peer.idle_unsubscribe",
    ] {
        assert!(!methods.contains(removed_method), "removed RPC method `{removed_method}` still in schema");
    }
    let callbacks: BTreeSet<&str> = schema["callbacks"].as_object().unwrap().keys().map(String::as_str).collect();
    for removed_cb in
        ["service.call", "provider.stream", "tool.call", "web.call", "entry.render", "markdown.transform_call"]
    {
        assert!(!callbacks.contains(removed_cb), "removed callback `{removed_cb}` still in schema");
    }
    assert!(callbacks.contains("callback.call"), "callback.call must be in schema callbacks: {callbacks:?}");
    let client_notes: BTreeSet<&str> =
        schema["clientNotifications"].as_object().unwrap().keys().map(String::as_str).collect();
    for removed_note in ["provider.stream_delta", "tool.update"] {
        assert!(!client_notes.contains(removed_note), "removed client notification `{removed_note}` still in schema");
    }
    assert!(client_notes.contains("callback.update"), "{client_notes:?}");
    assert!(!schema.to_string().contains("OkResult"), "legacy OkResult leaked into mare rpc schema");
}

/// What the provider check finds in `host`: contracts without a provider, and contract problems
/// (a provider that does not implement its contract is refused and reported).
fn provider_problems(host: &mare_host::Host) -> Vec<String> {
    let mut problems: Vec<String> = contracts()
        .iter()
        .filter(|(_, c)| c.owner.is_none())
        .map(|(name, _)| name)
        .filter(|name| host.kernel.service(name).is_none())
        .map(|name| format!("no built-in provider for `{name}`"))
        .collect();
    problems.extend(host.kernel.problems().into_iter().filter(|p| p.contains("service contract")));
    problems.extend(undeclared_functions(host));
    problems
}

/// Functions a full-contract provider's live implementation has but its contract does not
/// declare, looked at after startup: also what a provider added after `provide`.
fn undeclared_functions(host: &mare_host::Host) -> Vec<String> {
    let mut problems = vec![];
    for (name, contract) in contracts().iter().filter(|(_, c)| c.full) {
        let Some(table) = host.service_table(name) else { continue };
        for pair in table.pairs::<mlua::Value, mlua::Value>() {
            let (key, value) = pair.unwrap();
            if let (mlua::Value::String(key), mlua::Value::Function(_)) = (key, value) {
                let key = key.to_string_lossy();
                if !contract.methods.contains_key(&key) {
                    problems.push(format!("`{name}` implementation has `{key}`, which its contract does not declare"));
                }
            }
        }
    }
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
            .all_builtins()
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

/// Native test plugins that provide services for the tests (the native form of the old
/// the legacy provide of a name, impl and options): one plugin `p-<name>` per service name, written before the host
/// starts. `PROVIDE(name, impl, opts, parent?)` stores the spec (methods `function(self, caller, ...)`
/// as before, `opts.contract`, an optional parent class) in `mare._specs` and re-applies that plugin
/// (admission needs a running owner, which a plugin's apply has); it raises when nothing was
/// published and returns the disposer (drop the spec, re-apply: the plugin's fibers go).
const SVC_LUA: &str = r#"
    function PROVIDE(name, impl, opts, parent)
        mare._specs = mare._specs or {}
        local spec = { impl = impl, opts = opts, parent = parent }
        mare._specs[name] = spec
        local kernel = C.cordis:get("kernel")
        kernel:reload("p-" .. name)
        kernel:reload_barrier()
        if C.cordis:get(name) == nil then
            mare._specs[name] = nil
            error("provide refused: " .. name .. " :: " .. table.concat(kernel:problems(), " ; "), 0)
        end
        return function()
            if mare._specs[name] == spec then
                mare._specs[name] = nil
                kernel:reload("p-" .. name)
                kernel:reload_barrier()
            end
            return true
        end
    end
"#;

fn svc_plugin_source(name: &str) -> String {
    format!(
        r#"return {{ name = "p-{name}", provide = {{ "{name}" }}, apply = function(ctx)
  local spec = (mare._specs or {{}})["{name}"]
  if not spec then return end
  local Class = require("cordis").class("P_{name}", spec.parent or mare.Service)
  function Class:constructor(c)
    Class.super.constructor(self, c, "{name}", spec.opts and {{ contract = spec.opts.contract }} or nil)
  end
  for k, v in pairs(spec.impl) do Class[k] = function(self, ...) return v(self, self.ctx, ...) end end
  ctx:plugin(Class)
end }}"#
    )
}

/// Write the provider plugins for `names`; the host must be built with `user_plugins()`.
fn svc_plugins(env: &TestEnv, names: &[&str]) {
    let dir = env.config_dir().join("plugins");
    std::fs::create_dir_all(&dir).unwrap();
    for name in names {
        std::fs::write(dir.join(format!("p-{name}.lua")), svc_plugin_source(name)).unwrap();
    }
}

/// Counter-test: a provider missing a required contract method makes the same check fail.
#[tokio::test]
async fn a_provider_missing_a_required_method_fails_the_provider_check() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["usage"]);
        // the built-in usage provider is off: one provider per service, so a second one would be
        // refused as already provided before its contract is checked
        let host = env
            .host()
            .user_plugins()
            .faux(json!([]))
            .config(json!({ "plugins": { "usage": { "enabled": false } } }))
            .build()
            .await;
        expose(&host);
        assert!(provider_problems(&host).iter().all(|p| !(p.contains("usage") && p.contains("requires method"))));
        // a usage provider without `get` (required) is refused and reported
        exec(&host, SVC_LUA).await;
        exec(&host, "pcall(PROVIDE, 'usage', { totals = function() end })").await;
        let refused: bool = eval(&host, "return C.cordis:get('usage') == nil").await;
        assert!(refused);
        let problems = provider_problems(&host);
        assert!(
            problems.iter().any(|p| p.contains("usage") && p.contains("requires method")),
            "{problems:?} / {:?}",
            host.kernel.problems()
        );
        host.shutdown().await;
    })
    .await
}

/// Counter-test: under a full contract the implementation table has nothing the contract does
/// not declare. A usage provider with an extra function is refused and reported; a key the
/// contract does not declare is refused through the service view for every caller, not only for
/// work done for a peer.
#[tokio::test]
async fn a_full_contract_refuses_methods_it_does_not_declare() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["empty-svc", "usage"]);
        // the built-in usage provider is off: one provider per service, so a second one would be
        // refused as already provided before its contract is checked
        let host =
            env.host().user_plugins().faux(json!([])).config(json!({ "plugins": { "usage": { "enabled": false } } })).build().await;
        expose(&host);
        exec(&host, SVC_LUA).await;
        let usage_methods = r#"for _, m in ipairs({ "get", "totals", "context_tokens", "set_context", "cost_text", "rate_limits", "quota_lines" }) do"#;
        // a usage provider with exactly the contract's methods is accepted and then checked below
        exec(
            &host,
            &format!(
                r#"local impl = {{}}
                   {usage_methods}
                     impl[m] = function() end
                   end
                   PROVIDE("usage", impl)"#
            ),
        )
        .await;
        let read: String = eval(
            &host,
            r#"local ok, v = pcall(function() return C.cordis:get("usage").cost_of end)
               return (ok and v ~= nil) and "read" or "none""#,
        )
        .await;
        assert_eq!(read, "none", "a key the contract does not declare gives nothing");
        let called: bool =
            eval(&host, r#"return (pcall(function() return C.cordis:get("usage"):cost_of() end))"#).await;
        assert!(!called, "a method the contract does not declare is not callable");
        // a function added to the live implementation after `provide` is found too
        let usage = host.service_table("usage").unwrap();
        usage.raw_set("late", host.kernel.lua().create_function(|_, ()| Ok(())).unwrap()).unwrap();
        let problems = undeclared_functions(&host);
        assert_eq!(problems, ["`usage` implementation has `late`, which its contract does not declare"]);
        host.shutdown().await;
    })
    .await
}

/// The refusing half of the above (extra method, inherited method, empty full contract). A usage provider with an extra function is refused and reported; a key the
/// contract does not declare is refused through the service view for every caller, not only for
/// work done for a peer.
#[tokio::test]
async fn a_full_contract_refuses_a_class_method_it_does_not_declare() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["empty-svc", "usage"]);
        // the built-in usage provider is off: one provider per service, so a second one would be
        // refused as already provided before its contract is checked
        let host =
            env.host().user_plugins().faux(json!([])).config(json!({ "plugins": { "usage": { "enabled": false } } })).build().await;
        expose(&host);
        exec(&host, SVC_LUA).await;
        let usage_methods = r#"for _, m in ipairs({ "get", "totals", "context_tokens", "set_context", "cost_text", "rate_limits", "quota_lines" }) do"#;
        let taken = |host: &mare_host::Host| host.kernel.problems();
        // a refused provider is not published; the reason is a kernel problem
        exec(
            &host,
            &format!(
                r#"local impl = {{}}
                   {usage_methods}
                     impl[m] = function() end
                   end
                   impl.reset = function() end
                   pcall(PROVIDE, "usage", impl)"#
            ),
        )
        .await;
        assert!(!eval::<bool>(&host, r#"return C.cordis:get("usage") ~= nil"#).await, "accepted");
        let refused = taken(&host).join("\n");
        assert!(refused.contains("service `usage` method `reset` is not in its contract"), "{refused}");
        // a method inherited from a parent class is checked too (the native form of a prototype table)
        exec(
            &host,
            &format!(
                r#"local Base = require("cordis").class("UsageBase", mare.Service)
                   {usage_methods}
                     Base[m] = function() end
                   end
                   Base.reset = function() end
                   pcall(PROVIDE, "usage", {{}}, nil, Base)"#
            ),
        )
        .await;
        assert!(!eval::<bool>(&host, r#"return C.cordis:get("usage") ~= nil"#).await, "accepted");
        let prototype = taken(&host).join("\n");
        assert!(prototype.matches("method `reset` is not in its contract").count() >= 2, "{prototype}");
        // a full contract with no methods is still a full contract: nothing else is accepted,
        // and the proxy refuses every key (API2c: it was treated as no contract at all)
        let empty: String = eval(
            &host,
            r#"pcall(PROVIDE, "empty-svc", { reset = function() end }, { contract = { methods = {} } })
               local p = C.cordis:get("empty-svc")
               if p then
                 local ok2 = pcall(function() return p:reset() end)
                 return ok2 and "accepted and callable" or "accepted"
               end
               return "refused""#,
        )
        .await;
        assert_eq!(empty, "refused");
        let empty_problem = taken(&host).join("\n");
        assert!(
            empty_problem.lines().any(|l| l.contains("empty-svc") && l.contains("method `reset` is not in its contract")),
            "{empty_problem}"
        );
        let problems = provider_problems(&host);
        assert!(problems.iter().any(|p| p.contains("`reset` is not in its contract")), "{problems:?}");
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
/// missing declaration. A name-only contract (`required`/`optional`, not yet migrated) says
/// nothing about exposure: each name is declared on the public class or an internal one
/// extending it, and the public class declares nothing outside the contract.
fn luals_problems(
    contracts: &BTreeMap<String, mare_kernel::ServiceContract>,
    classes: &BTreeMap<String, BTreeSet<String>>,
    public: &Methods,
    internal: &Methods,
) -> Vec<String> {
    let mut problems = vec![];
    for (service, contract) in contracts {
        if contract.owner.is_some() {
            continue;
        }
        let Some(class_set) = classes.get(service) else {
            problems.push(format!("ctx.lua types no class for service `{service}`"));
            continue;
        };
        // a service typed by several classes (a ctx field, an inject overload): each class is a
        // way in, so each must declare the whole contract on its own (never their union)
        for class in class_set {
            let declared = public.get(class).cloned().unwrap_or_default();
            let spi = internal.get(class).cloned().unwrap_or_default();
            class_problems(&mut problems, service, contract, class, &declared, &spi);
        }
    }
    problems
}

fn class_problems(
    problems: &mut Vec<String>,
    service: &str,
    contract: &mare_kernel::ServiceContract,
    class: &str,
    declared: &BTreeSet<String>,
    spi: &BTreeSet<String>,
) {
    use mare_kernel::contracts::Expose;
    if !contract.full {
        let spi_methods: BTreeSet<&String> = contract.methods.keys().collect();
        for (method, spec) in &contract.methods {
            if spec.expose == Expose::Spi {
                if !spi.contains(method) {
                    problems.push(format!(
                        "{service}.{method} (spi) is not declared on an internal class extending {class}"
                    ));
                }
                if declared.contains(method) {
                    problems.push(format!("{service}.{method} (spi) is in the public {class}"));
                }
            }
        }
        let names: BTreeSet<&String> =
            contract.required.iter().chain(&contract.optional).filter(|n| !spi_methods.contains(*n)).collect();
        for name in &names {
            if !declared.contains(*name) && !spi.contains(*name) {
                problems.push(format!("{service}.{name} is not declared on {class} or an internal class extending it"));
            }
        }
        for method in declared {
            if !names.contains(method) {
                problems.push(format!("{class}:{method} is declared but not in the `{service}` contract"));
            }
        }
        return;
    }
    for (method, spec) in &contract.methods {
        match spec.expose {
            Expose::Remote => {}
            Expose::Spi if !spi.contains(method) => problems
                .push(format!("{service}.{method} (spi) is not declared on an internal class extending {class}")),
            Expose::Spi if declared.contains(method) => {
                problems.push(format!("{service}.{method} (spi) is in the public {class}"))
            }
            Expose::Spi => {}
            _ if !declared.contains(method) => problems.push(format!("{service}.{method} is not declared on {class}")),
            _ => {}
        }
    }
    for method in declared {
        if !contract.methods.contains_key(method) {
            problems.push(format!("{class}:{method} is declared but not in the `{service}` contract"));
        }
    }
}

type Methods = BTreeMap<String, BTreeSet<String>>;

/// Service -> the classes ctx.lua types it with: `---@field <service> <Class>` and
/// `---@overload fun(self: mare.Ctx, name: "<service>"): <Class>|nil` (ctx:inject).
fn luals_inputs() -> (BTreeMap<String, BTreeSet<String>>, Methods, Methods) {
    let ctx = std::fs::read_to_string(preset().join("types/mare/services/ctx.lua")).unwrap();
    let field = regex::Regex::new(r"(?m)^---@field ([\w-]+) ([\w.]+)").unwrap();
    let inject =
        regex::Regex::new(r#"(?m)^---@overload fun\(self: mare\.Ctx, name: "([\w-]+)"\): ([\w.]+)\|nil"#).unwrap();
    let mut classes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for c in field.captures_iter(&ctx).chain(inject.captures_iter(&ctx)) {
        classes.entry(c[1].to_owned()).or_default().insert(c[2].to_owned());
    }
    (classes, luals_methods("types"), internal_by_public())
}

#[test]
fn contract_methods_and_luals_service_types_agree() {
    let (classes, public, internal) = luals_inputs();
    let problems = luals_problems(&contracts(), &classes, &public, &internal);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Counter-test: a name-only contract (permissions: `required`/`optional`) is checked too;
/// dropping `PermissionsService:set` from its LuaLS class fails.
#[test]
fn a_name_only_contract_is_checked_against_its_luals_class() {
    let contracts = contracts();
    let permissions = &contracts["permissions"];
    assert!(permissions.methods.is_empty() && permissions.required.iter().any(|n| n == "set"));
    let (classes, mut public, internal) = luals_inputs();
    let class = classes["permissions"].iter().next().unwrap().clone();
    assert_eq!(classes["permissions"].len(), 1);
    assert!(public.get_mut(&class).unwrap().remove("set"), "{class} declares set");
    let problems = luals_problems(&contracts, &classes, &public, &internal);
    assert_eq!(problems, [format!("permissions.set is not declared on {class} or an internal class extending it")]);
}

/// Counter-test: a service typed by two classes (a ctx field and an inject overload) is checked
/// class by class; a method missing from one is not hidden by the other.
#[test]
fn every_class_of_a_service_declares_its_contract() {
    let lua = mlua::Lua::new();
    let value: mlua::Value = lua.load("return { m = { required = { 'status', 'list' } } }").eval().unwrap();
    let contracts = mare_kernel::contracts::parse_contracts(&lua, value).unwrap();
    let classes: BTreeMap<String, BTreeSet<String>> =
        [("m".into(), ["A".into(), "B".into()].into())].into_iter().collect();
    let both: Methods =
        [("A".into(), ["status".into(), "list".into()].into()), ("B".into(), ["status".into(), "list".into()].into())]
            .into_iter()
            .collect();
    assert!(luals_problems(&contracts, &classes, &both, &BTreeMap::new()).is_empty());
    let split: Methods =
        [("A".into(), ["status".into()].into()), ("B".into(), ["status".into(), "list".into()].into())]
            .into_iter()
            .collect();
    let problems = luals_problems(&contracts, &classes, &split, &BTreeMap::new());
    assert_eq!(problems, ["m.list is not declared on A or an internal class extending it"]);
}

/// A contract's `errors` define the service's own codes (`name = { doc, data? }`, data a JSON
/// Schema), raised as `<service>.<name>`; a method's `errors` lists the ones it raises.
#[test]
fn contract_errors_are_declared_names() {
    let parse = |errors: &str, method: &str| {
        let lua = mlua::Lua::new();
        let value: mlua::Value = lua
            .load(format!("return {{ s = {{ errors = {errors}, methods = {{ f = {{ doc = 'f'{method} }} }} }} }}"))
            .eval()
            .unwrap();
        mare_kernel::contracts::parse_contracts(&lua, value)
    };
    let good = "{ not_found = { doc = 'no such thing', data = { type = 'object' } }, busy = { doc = 'later' } }";
    let contracts = parse(good, ", errors = { 'busy' }").unwrap();
    let declared = mare_kernel::contracts::declared_errors("s", &contracts["s"]);
    assert_eq!(declared["s.not_found"], json!({ "doc": "no such thing", "data": { "type": "object" } }));
    assert_eq!(declared["s.busy"], json!({ "doc": "later" }));
    for bad in [
        "{ NotFound = { doc = 'x' } }",
        "{ ['not-found'] = { doc = 'x' } }",
        "{ not_found = 'x' }",
        "{ not_found = { doc = 'x', data = { type = 'nope' } } }",
        "{ not_found = { doc = 'x', extra = 1 } }",
        "'x'",
    ] {
        assert!(parse(bad, "").is_err(), "{bad} was accepted");
    }
    assert!(parse(good, ", errors = { 'missing' }").is_err(), "a method listed an undeclared error");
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
    let classes: BTreeMap<String, BTreeSet<String>> =
        [("a".into(), ["A".into()].into()), ("b".into(), ["B".into()].into())].into_iter().collect();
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
    // installed by the host's approval path when an agent runs tools
    ("mare.subagent.permission_commit", "installed by the host approval path"),
    ("mare.subagent.permission_lift", "installed by the host approval path"),
    ("mare.subagent.rule_lift", "installed by the host approval path"),
    // installed when a frontend is attached
    ("ui.approve", "installed with a frontend"),
    ("ui.confirm", "installed with a frontend"),
    ("ui.editor", "installed with a frontend"),
    ("ui.input", "installed with a frontend"),
    ("ui.questions", "installed with a frontend"),
    ("ui.select", "installed with a frontend"),
];

/// Declared config primitives checked in init.lua. `caller_site` is also used to track runtime writes.
const CONFIG_ONLY: &[&str] = &[
    "mare.caller_site",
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

/// The last line of the init.lua checks: reaching it proves every check before it ran and held.
const INIT_RAN: &str = "api parity: every init.lua check ran";

/// Run `assert(type(name) == 'function')` for each name in a real init.lua; the config error
/// the host reports (the file always ends by raising INIT_RAN).
async fn init_lua_checks(names: &[&str]) -> String {
    let env = TestEnv::new().await;
    let mut checks: String = names
        .iter()
        .map(|name| format!("assert(type({name}) == 'function', '{name} is not a function in init.lua')\n"))
        .collect();
    let _ = writeln!(checks, "error('{INIT_RAN}')");
    std::fs::create_dir_all(env.config_dir()).unwrap();
    std::fs::write(env.config_dir().join("init.lua"), checks).unwrap();
    // a config error is the expected outcome here, so not the builder's no-problems host
    let host = mare_host::Host::new(env.host().user_config(false).faux(json!([])).opts).await.unwrap();
    let error = host.config_error().expect("init.lua ran and raised its last line");
    host.shutdown().await;
    error
}

/// Counter-test: a config-time function that does not exist fails the init.lua checks, which
/// therefore really run.
#[tokio::test]
async fn a_missing_config_time_function_fails_the_init_lua_checks() {
    local(async {
        let error = init_lua_checks(&["mare.model", "mare.no_such_config_function"]).await;
        assert!(error.contains("mare.no_such_config_function is not a function in init.lua"), "{error}");
        assert!(!error.contains(INIT_RAN), "{error}");
    })
    .await
}

#[tokio::test]
async fn exec_path_helpers_are_not_public_runtime_functions() {
    local(async {
        let env = TestEnv::new().await;
        let host = env.host().faux(json!([])).no_session().build().await;
        let (process_private, nul_private): (bool, bool) =
            eval(&host, "return mare.exec.check_process_path == nil, mare.exec.reject_nul_path == nil").await;
        assert!(process_private, "the stdlib process-path checker must not be on mare.exec");
        assert!(nul_private, "the stdlib NUL-path checker must not be on mare.exec");
        host.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn caller_site_replaces_the_legacy_underscore_helper() {
    local(async {
        let error = init_lua_checks(&["mare.caller_site"]).await;
        assert!(error.contains(INIT_RAN) && !error.contains("is not a function"), "{error}");
        let env = TestEnv::new().await;
        let host = env.host().faux(json!([])).no_session().build().await;
        let (new_exists, old_absent): (bool, bool) =
            eval(&host, "return type(mare.caller_site) == 'function', mare._where == nil").await;
        assert!(new_exists, "runtime option-source tracking still needs caller_site");
        assert!(old_absent, "the old underscore alias must be removed");
        host.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn primitive_types_match_the_runtime_both_ways() {
    local(async {
        // the init.lua-only functions exist where they are documented to
        let error = init_lua_checks(CONFIG_ONLY).await;
        assert!(error.contains(INIT_RAN) && !error.contains("is not a function"), "{error}");
        let env = TestEnv::new().await;
        let host = env.host().faux(json!([])).build().await;
        let runtime: String = eval(
            &host,
            r#"
            local out, seen = {}, {}
            local function walk(prefix, t, depth)
                if seen[t] or depth > 4 then return end
                seen[t] = true
                for k, v in pairs(t) do
                    -- `super` is a class's inheritance link (mare.Service -> cordis.Service): its
                    -- methods are the parent's, typed under types/cordis
                    if type(k) == "string" and not k:match("^_") and k ~= "super" then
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
        let lies: Vec<_> = declared.iter().filter(|n| !runtime.contains(*n) && !absent.contains(n.as_str())).collect();
        let hidden: Vec<_> = runtime.iter().filter(|n| !declared.contains(*n)).collect();
        assert!(lies.is_empty(), "typed but not in the runtime: {lies:?}");
        assert!(hidden.is_empty(), "public at runtime but untyped: {hidden:?}");
        // the exemptions stay true: they shrink, never rot
        for name in &absent {
            assert!(declared.contains(*name), "exemption `{name}` is no longer declared: drop it");
        }
        host.shutdown().await;
    })
    .await
}

fn service_classes() -> BTreeMap<String, String> {
    let ctx = std::fs::read_to_string(preset().join("types/mare/services/ctx.lua")).unwrap();
    let field = regex::Regex::new(r"(?m)^---@field ([\w-]+) ([\w.]+)").unwrap();
    field.captures_iter(&ctx).map(|c| (c[1].to_owned(), c[2].to_owned())).collect()
}

/// The LuaLS service types generated from the contracts are current (SPEC 5.8.1 part four):
/// `types/mare/services/<service>.gen.lua` equals what the contract generates now, and no
/// generated file outlives its contract. `UPDATE_GENERATED=1` rewrites them.
#[test]
fn generated_luals_are_current() {
    let dir = preset().join("types/mare/services");
    let classes = service_classes();
    let mut expected = BTreeSet::new();
    for (service, contract) in contracts().iter().filter(|(_, c)| c.full) {
        let class = classes.get(service).unwrap_or_else(|| panic!("ctx.lua has no field for `{service}`"));
        let text = mare_kernel::contracts::luals_types(service, class, contract);
        let path = dir.join(format!("{service}.gen.lua"));
        expected.insert(path.clone());
        if std::env::var_os("UPDATE_GENERATED").is_some() {
            std::fs::write(&path, &text).unwrap();
        }
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            current == text,
            "{} is stale: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current",
            path.display()
        );
    }
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.to_string_lossy().ends_with(".gen.lua") {
            assert!(expected.contains(&path), "{} has no contract behind it", path.display());
        }
    }
    // C6: generated event declarations (`types/mare/events.gen.lua`) stay byte-for-byte current.
    let events_path = preset().join("types/mare/events.gen.lua");
    let events_text = mare_kernel::contracts::luals_events(&contracts());
    if std::env::var_os("UPDATE_GENERATED").is_some() {
        std::fs::write(&events_path, &events_text).unwrap();
    }
    let events_current = std::fs::read_to_string(&events_path).unwrap_or_default();
    assert!(
        events_current == events_text,
        "{} is stale: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current",
        events_path.display()
    );
}

/// Counter-test: changing only a parameter's or the result's type (not a method name) changes
/// the generated declaration, so the freshness check fails on a stale signature.
#[test]
fn a_type_only_change_changes_the_generated_declaration() {
    let render = |param: &str, result: &str| {
        let lua = mlua::Lua::new();
        let value: mlua::Value = lua
            .load(format!(
                "return {{ s = {{ methods = {{ f = {{ doc = 'f', expose = 'both', order = {{ 'x' }}, \
                 params = {{ type = 'object', properties = {{ x = {{ type = '{param}' }} }}, additionalProperties = false }}, \
                 result = {{ type = '{result}' }} }} }} }} }}"
            ))
            .eval()
            .unwrap();
        let contracts = mare_kernel::contracts::parse_contracts(&lua, value).unwrap();
        mare_kernel::contracts::luals_types("s", "S", &contracts["s"])
    };
    let base = render("string", "string");
    assert!(
        base.contains("---@param x? string")
            && base.contains("---@return string")
            && base.contains("function M:f(x) end")
    );
    assert_ne!(base, render("integer", "string"), "a parameter type change must show");
    assert_ne!(base, render("string", "boolean"), "a result type change must show");
}

/// One-method contract `s.f` from a Lua literal of the method's fields.
fn render_method(fields: &str) -> String {
    let lua = mlua::Lua::new();
    let value: mlua::Value = lua
        .load(format!("return {{ s = {{ methods = {{ f = {{ doc = 'f', expose = 'both', {fields} }} }} }} }}"))
        .eval()
        .unwrap();
    let contracts = mare_kernel::contracts::parse_contracts(&lua, value).unwrap();
    mare_kernel::contracts::luals_types("s", "S", &contracts["s"])
}

/// Counter-test: a field of the trailing opts becoming required changes the declaration (opts
/// is then required too), so a stale optional signature fails the freshness check.
#[test]
fn a_required_trailing_option_changes_the_generated_declaration() {
    let render = |required: &str| {
        render_method(&format!(
            "result = {{ type = 'string' }}, order = {{ 'x', '...' }}, params = {{ type = 'object', properties = {{ x = {{ type = 'string' }}, \
             save = {{ type = 'boolean' }} }}, {required}additionalProperties = false }}"
        ))
    };
    // without a `required` list, and with save required
    let optional = render("");
    assert!(optional.contains("---@param opts? {save?: boolean}"), "{optional}");
    let required = render("required = { 'save' }, ");
    assert!(required.contains("---@param opts {save: boolean}"), "{required}");
}

/// Counter-test: an object with named fields also types its other fields
/// (`additionalProperties`); changing only that type changes the declaration.
#[test]
fn an_additional_properties_type_change_changes_the_generated_declaration() {
    let render = |extra: &str| {
        render_method(&format!(
            "result = {{ type = 'object', properties = {{ a = {{ type = 'string' }} }}, \
             additionalProperties = {{ type = '{extra}' }} }}"
        ))
    };
    let base = render("string");
    assert!(base.contains("---@return {a?: string, [string]: string}"), "{base}");
    assert_ne!(base, render("integer"), "an additionalProperties type change must show");
}

/// Counter-test: a schema titled with a LuaLS class (`title = "mare.X"`, a JSON Schema
/// annotation with no RPC meaning) is declared as that class.
#[test]
fn a_titled_schema_is_declared_as_its_class() {
    let render = |title: &str| {
        render_method(&format!(
            "result = {{ type = 'object', {title}properties = {{ a = {{ type = 'string' }} }}, additionalProperties = false }}"
        ))
    };
    assert!(render("").contains("---@return {a?: string}"));
    assert!(render("title = 'mare.Thing', ").contains("---@return mare.Thing"));
}

/// A class's fields: name -> (optional `?`, LuaLS type).
type ClassFields = BTreeMap<String, BTreeMap<String, (bool, String)>>;

/// The `---@field` lines of every class in `types/`.
fn class_fields() -> ClassFields {
    let field = regex::Regex::new(r"^---@field (\w+)(\??) (\S+)").unwrap();
    let class = regex::Regex::new(r"^---@class ([\w.]+)").unwrap();
    let mut fields = ClassFields::new();
    for (_, text) in read_all("types") {
        let mut current = None;
        for line in text.lines() {
            if let Some(c) = class.captures(line) {
                current = Some(c[1].to_owned());
            } else if let (Some(c), Some(name)) = (field.captures(line), &current) {
                fields.entry(name.clone()).or_default().insert(c[1].to_owned(), (&c[2] == "?", c[3].to_owned()));
            } else if !line.starts_with("---") {
                current = None;
            }
        }
    }
    fields
}

/// Where a titled schema and its class must differ: a class type richer than JSON Schema can say.
/// The class must declare exactly this type, and every entry must still be in use.
const RICHER_THAN_SCHEMA: &[(&str, &str, &str)] =
    &[("mare.ThemeSnapshot", "styles", "table<string,mare.Style>"), ("mare.ThemeSnapshot", "component", "mare.Node")];

/// A schema titled with a LuaLS class and that class describe the same fields (names, which are
/// optional, and types), so returning the class name loses nothing.
fn titled_class_problems(
    contracts: &BTreeMap<String, mare_kernel::ServiceContract>,
    classes: &ClassFields,
) -> (usize, Vec<String>) {
    let mut problems = vec![];
    let mut titled = 0;
    for (service, contract) in contracts {
        for (method, spec) in &contract.methods {
            let Some(title) = spec.result.get("title").and_then(Value::as_str) else { continue };
            titled += 1;
            let properties = spec.result["properties"].as_object().unwrap();
            let required: BTreeSet<&str> =
                spec.result["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let fields = classes.get(title).cloned().unwrap_or_default();
            let declared: BTreeSet<&String> = fields.keys().collect();
            let expected: BTreeSet<&String> = properties.keys().collect();
            if declared != expected {
                problems.push(format!("{service}.{method}: class {title} fields {declared:?} vs schema {expected:?}"));
            }
            let compact = |t: &str| t.chars().filter(|c| !c.is_whitespace()).collect::<String>();
            for (name, schema) in properties {
                let Some((optional, kind)) = fields.get(name) else { continue };
                if *optional == required.contains(name.as_str()) {
                    problems.push(format!(
                        "{title}.{name} is {} in the class, {} in the {service}.{method} schema",
                        if *optional { "optional" } else { "required" },
                        if required.contains(name.as_str()) { "required" } else { "optional" },
                    ));
                }
                let richer = RICHER_THAN_SCHEMA.iter().find(|(c, f, _)| *c == title && f == name).map(|(_, _, t)| *t);
                let want =
                    richer.map(str::to_owned).unwrap_or_else(|| mare_kernel::contracts::luals_schema_type(schema));
                if compact(kind) != compact(&want) {
                    problems.push(format!(
                        "{title}.{name} is `{kind}` in the class, `{want}` from the {service}.{method} schema"
                    ));
                }
            }
        }
    }
    for (class, name, _) in RICHER_THAN_SCHEMA {
        if !classes.get(*class).is_some_and(|f| f.contains_key(*name)) {
            problems.push(format!("exception {class}.{name} is no longer a field: drop it"));
        }
    }
    (titled, problems)
}

#[test]
fn titled_schemas_and_their_classes_have_the_same_fields() {
    let (titled, problems) = titled_class_problems(&contracts(), &class_fields());
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert!(titled >= 5, "theme (4) + status.get (1) return titled snapshots");
}

/// Counter-test: a class field that becomes optional, or changes type, while the schema keeps it
/// required and typed, fails the check (the reviewer's revision integer -> revision? string).
#[test]
fn a_class_field_that_drifts_from_its_schema_fails_the_check() {
    let contracts = contracts();
    let pristine = class_fields();
    assert!(titled_class_problems(&contracts, &pristine).1.is_empty());
    for (optional, kind) in [(true, "integer"), (false, "string"), (true, "string")] {
        let mut drifted = pristine.clone();
        drifted.get_mut("mare.ThemeSnapshot").unwrap().insert("revision".into(), (optional, kind.into()));
        let problems = titled_class_problems(&contracts, &drifted).1;
        assert!(
            problems.iter().any(|p| p.contains("revision")),
            "revision{} {kind} passed",
            if optional { "?" } else { "" }
        );
    }
    // a richer type outside the registered exceptions is drift too
    let mut drifted = pristine.clone();
    drifted.get_mut("mare.ThemeSnapshot").unwrap().insert("icons".into(), (false, "table<string,mare.Style>".into()));
    assert!(titled_class_problems(&contracts, &drifted).1.iter().any(|p| p.contains("icons")));
}

/// The Lua-only types the hand-written declarations had stay in the generated ones: login's
/// callback signatures, the quota fields of rate limits.
#[test]
fn generated_declarations_keep_lua_only_types() {
    let dir = preset().join("types/mare/services");
    let llm = std::fs::read_to_string(dir.join("llm.gen.lua")).unwrap();
    for callback in [
        "say?: fun(text: string)",
        "ask?: (fun(title: string, opts?: table): string|nil)",
        "choose?: (fun(title: string, items: table[]): integer|nil)",
    ] {
        assert!(llm.contains(callback), "llm.gen.lua lost `{callback}`");
    }
    let theme = std::fs::read_to_string(dir.join("theme.gen.lua")).unwrap();
    for method in ["get", "select", "preview", "cancel_preview"] {
        let declaration = theme.split("\nfunction M:").find(|d| d.starts_with(&format!("{method}("))).map(|_| ());
        assert!(declaration.is_some(), "theme.gen.lua has no {method}");
    }
    assert_eq!(
        theme.matches("---@return mare.ThemeSnapshot\n").count(),
        4,
        "theme snapshots keep their class: {theme}"
    );
    let status = std::fs::read_to_string(dir.join("status.gen.lua")).unwrap();
    assert!(status.contains("---@return mare.Status\nfunction M:get() end"), "status.gen.lua: {status}");
    let usage = std::fs::read_to_string(dir.join("usage.gen.lua")).unwrap();
    let window = "{reset_at?: number, used_percent: number, window_minutes?: number, [string]: any}";
    assert!(usage.contains("reached?: string"), "usage.gen.lua lost `reached?: string`");
    for field in [
        format!("primary?: {window}"),
        format!("secondary?: {window}"),
        "credits?: string".to_owned(),
        "reached?: string".to_owned(),
    ] {
        assert!(usage.contains(&field), "usage.gen.lua lost `{field}`");
    }
    let jobs = std::fs::read_to_string(dir.join("jobs.gen.lua")).unwrap();
    for method in ["background", "cancel", "list", "read"] {
        let declaration = jobs.split("\nfunction M:").find(|d| d.starts_with(&format!("{method}("))).map(|_| ());
        assert!(declaration.is_some(), "jobs.gen.lua has no {method}");
    }
    let mcp = std::fs::read_to_string(dir.join("mcp.gen.lua")).unwrap();
    for method in [
        "list_servers",
        "list_tools",
        "connect",
        "reconnect",
        "list_resources",
        "read_resource",
        "list_prompts",
        "get_prompt",
    ] {
        let declaration = mcp.split("\nfunction M:").find(|d| d.starts_with(&format!("{method}("))).map(|_| ());
        assert!(declaration.is_some(), "mcp.gen.lua has no {method}");
    }
    assert!(mcp.contains("mare.McpServerStatus"), "mcp.gen.lua lost mare.McpServerStatus: {mcp}");
    let terminal = std::fs::read_to_string(dir.join("terminal.gen.lua")).unwrap();
    for method in ["create", "send", "read", "signal", "resize", "close", "list"] {
        let declaration = terminal.split("\nfunction M:").find(|d| d.starts_with(&format!("{method}("))).map(|_| ());
        assert!(declaration.is_some(), "terminal.gen.lua has no {method}");
    }
    assert!(terminal.contains("terminal_id"), "terminal.gen.lua must use terminal_id");
    assert!(!terminal.contains("session_id"), "terminal.gen.lua must not keep session_id");
}

#[test]
fn jobs_contract_declares_derived_rpc_and_access_levels() {
    use mare_kernel::contracts::{Access, Expose};
    let all = contracts();
    let jobs = all.get("jobs").expect("jobs contract must exist");
    assert!(jobs.full, "jobs must have a full contract, not name-only");
    for method in ["start", "track", "get", "write", "list", "read", "background", "cancel"] {
        assert!(jobs.methods.contains_key(method), "jobs contract missing `{method}`");
    }
    for (method, expected_access) in
        [("list", Access::Peer), ("read", Access::Peer), ("background", Access::Peer), ("cancel", Access::Peer)]
    {
        let spec = &jobs.methods[method];
        assert_eq!(spec.expose, Expose::Both, "jobs.{method} must be expose = both");
        assert_eq!(spec.access, expected_access, "jobs.{method} access mismatch");
        assert!(
            !AWAITING_CONTRACT.contains(&format!("jobs.{method}").as_str()),
            "jobs.{method} must leave AWAITING_CONTRACT"
        );
    }
}

#[test]
fn compact_contract_exposes_cancel_without_abort() {
    let all = contracts();
    let methods = &all["compact"].methods;
    assert!(methods.contains_key("cancel"));
    assert!(!methods.contains_key("abort"));
}

#[test]
fn context_contract_exposes_suppress_without_remove() {
    let all = contracts();
    let methods = &all["context"].methods;
    assert!(methods.contains_key("suppress"));
    assert!(!methods.contains_key("remove"));
}

#[test]
fn status_contract_is_full_and_derived() {
    let all = contracts();
    let status = all.get("status").expect("status contract missing");
    assert!(!status.methods.is_empty(), "status must have a full contract, not name-only");
    let get = status.methods.get("get").expect("status.get missing from contract");
    assert_eq!(get.expose, mare_kernel::contracts::Expose::Both);
    assert_eq!(get.access, mare_kernel::contracts::Access::PeerDefault);
    assert_eq!(get.scope, mare_kernel::contracts::Scope::Host);
    assert_eq!(get.result.get("title").and_then(Value::as_str), Some("mare.Status"));

    let derived_methods = derived();
    assert!(derived_methods.contains_key("status.get"), "status.get must be derived from contracts");

    let proto_schema = mare_protocol::schema();
    let proto_methods = proto_schema["methods"].as_object().unwrap();
    assert!(!proto_methods.contains_key("status.get"), "status.get must leave hand-written mare-protocol schema");
}

#[test]
fn query_contract_is_full_and_derived() {
    let all = contracts();
    let query = all.get("query").expect("query contract missing");
    assert!(!query.methods.is_empty(), "query must have a full contract, not name-only");

    let call = query.methods.get("call").expect("query.call missing from contract");
    assert_eq!(call.expose, mare_kernel::contracts::Expose::Both);
    assert_eq!(call.access, mare_kernel::contracts::Access::Peer);

    let providers = query.methods.get("providers").expect("query.providers missing from contract");
    assert_eq!(providers.expose, mare_kernel::contracts::Expose::Both);
    assert_eq!(providers.access, mare_kernel::contracts::Access::Peer);

    let supports = query.methods.get("supports").expect("query.supports missing from contract");
    assert_eq!(supports.expose, mare_kernel::contracts::Expose::Lua);

    let register = query.methods.get("register").expect("query.register missing from contract");
    assert_eq!(register.expose, mare_kernel::contracts::Expose::Lua);
    assert_eq!(register.access, mare_kernel::contracts::Access::Primary);
    assert!(register.registration);

    let derived_methods = derived();
    assert!(derived_methods.contains_key("query.call"), "query.call must be derived from contracts");
    assert!(derived_methods.contains_key("query.providers"), "query.providers must be derived from contracts");

    let proto_schema = mare_protocol::schema();
    let proto_methods = proto_schema["methods"].as_object().unwrap();
    assert!(!proto_methods.contains_key("query.call"), "query.call must leave mare-protocol schema");
    assert!(!proto_methods.contains_key("query.providers"), "query.providers must leave mare-protocol schema");
}

#[test]
fn mcp_contract_declares_renamed_rpc_and_access_levels() {
    use mare_kernel::contracts::{Access, Expose};
    let all = contracts();
    let mcp = all.get("mcp").expect("mcp contract must exist");
    assert!(mcp.full, "mcp must have a full contract, not name-only");
    for method in [
        "catalog",
        "list_servers",
        "list_tools",
        "connect",
        "reconnect",
        "list_resources",
        "read_resource",
        "list_prompts",
        "get_prompt",
    ] {
        assert!(mcp.methods.contains_key(method), "mcp contract missing `{method}`");
    }
    assert_eq!(mcp.methods["catalog"].expose, Expose::Lua);
    for (method, expected_access) in [
        ("list_servers", Access::Peer),
        ("list_tools", Access::Peer),
        ("list_resources", Access::Peer),
        ("read_resource", Access::Peer),
        ("list_prompts", Access::Peer),
        ("get_prompt", Access::Peer),
        ("connect", Access::Primary),
        ("reconnect", Access::Primary),
    ] {
        let spec = &mcp.methods[method];
        assert_eq!(spec.expose, Expose::Both, "mcp.{method} must be expose = both");
        assert_eq!(spec.access, expected_access, "mcp.{method} access mismatch");
    }
    for legacy in [
        "mcp.servers",
        "mcp.list",
        "mcp.connect",
        "mcp.reconnect",
        "mcp.resources",
        "mcp.read",
        "mcp.prompts",
        "mcp.get",
    ] {
        assert!(!AWAITING_CONTRACT.contains(&legacy), "{legacy} must leave AWAITING_CONTRACT");
    }
}

#[test]
fn terminal_contract_declares_terminal_id_access_and_max_bytes() {
    let all = contracts();
    let term = all.get("terminal").expect("terminal contract must exist");
    assert!(term.full, "terminal must have a full contract, not name-only");

    for (method, expected_access) in [
        ("create", "primary"),
        ("send", "primary"),
        ("read", "peer"),
        ("signal", "primary"),
        ("resize", "primary"),
        ("close", "primary"),
        ("list", "peer"),
    ] {
        let spec = term.methods.get(method).unwrap_or_else(|| panic!("missing terminal.{method}"));
        assert!(spec.remote(), "terminal.{method} must be remote-exposed");
        assert_eq!(spec.access_name(), expected_access, "terminal.{method} access level");
    }

    for method in ["send", "read", "signal", "resize", "close"] {
        let params = &term.methods[method].params;
        assert!(
            params.pointer("/properties/terminal_id").is_some(),
            "terminal.{method} params must declare terminal_id"
        );
        assert!(
            params.pointer("/properties/session_id").is_none(),
            "terminal.{method} params must not keep session_id"
        );
    }

    for method in ["send", "read"] {
        let desc = term.methods[method]
            .params
            .pointer("/properties/max_bytes/description")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert!(!desc.is_empty(), "terminal.{method} max_bytes must have contract description");
    }
}

#[test]
fn fs_contract_is_full_and_derived() {
    use mare_kernel::contracts::{Access, Expose};
    let contracts = contracts();
    let fs = contracts.get("fs").expect("fs contract missing");
    assert!(fs.full, "fs must have a full contract, not name-only");
    for (method, expected_access) in
        [("read", Access::Peer), ("write", Access::Primary), ("list", Access::Peer), ("stat", Access::Peer)]
    {
        let spec = fs.methods.get(method).unwrap_or_else(|| panic!("fs.{method} missing from contracts/fs.lua"));
        assert!(matches!(spec.expose, Expose::Both | Expose::Remote), "fs.{method} must be remotely exposed");
        assert_eq!(spec.access, expected_access, "fs.{method} access mismatch");
        assert!(
            !AWAITING_CONTRACT.contains(&format!("fs.{method}").as_str()),
            "fs.{method} still in AWAITING_CONTRACT"
        );
    }
    assert!(!mare_kernel::contracts::PROTOCOL_ROOTS.contains(&"fs"), "`fs` must be removed from PROTOCOL_ROOTS");
    let derived = derived();
    for (method, expected_schema_key) in
        [("fs.read", "data_base64"), ("fs.write", "data_base64"), ("fs.list", "data"), ("fs.stat", "is_file")]
    {
        let entry = derived.get(method).unwrap_or_else(|| panic!("{method} missing from derived contract schema"));
        let serialized = entry.to_string();
        assert!(
            serialized.contains(expected_schema_key),
            "{method} schema missing `{expected_schema_key}`: {serialized}"
        );
    }
    let generated =
        std::fs::read_to_string(preset().join("types/mare/services/fs.gen.lua")).expect("fs.gen.lua missing");
    assert!(generated.contains("---@class mare.FsService"), "{generated}");
}

#[test]
fn pkg_contract_is_full_and_derived() {
    use mare_kernel::contracts::Access;
    let contracts = contracts();
    let pkg = contracts.get("pkg").expect("pkg contract missing");
    assert!(pkg.full, "pkg must be a full contract");
    for (method, expected_access) in [
        ("list", Access::Peer),
        ("install", Access::Primary),
        ("update", Access::Primary),
        ("uninstall", Access::Primary),
    ] {
        let spec = pkg.methods.get(method).unwrap_or_else(|| panic!("pkg.{method} missing"));
        assert!(spec.remote(), "pkg.{method} must be remote");
        assert!(spec.typed, "pkg.{method} must be typed");
        assert_eq!(spec.access, expected_access, "pkg.{method} access mismatch");
    }
    assert!(pkg.methods.contains_key("news"), "pkg.news must be declared");
    assert!(pkg.methods.contains_key("choose_extras"), "pkg.choose_extras must be declared");
    assert!(pkg.errors.contains_key("failed"), "pkg contract must declare `failed` error");
    assert!(!mare_kernel::contracts::PROTOCOL_ROOTS.contains(&"packages"), "`packages` must leave PROTOCOL_ROOTS");

    let schema = rpc_schema();
    let methods = schema["methods"].as_object().unwrap();
    for removed in ["packages.status", "packages.install", "packages.update", "packages.remove", "packages.dirs"] {
        assert!(!methods.contains_key(removed), "{removed} must be removed from mare rpc schema");
    }
    for added in ["pkg.list", "pkg.install", "pkg.update", "pkg.uninstall"] {
        assert!(methods.contains_key(added), "{added} missing from mare rpc schema");
    }
}

#[test]
fn spill_contract_is_full_and_derived() {
    let all = contracts();
    assert!(!all.contains_key("output"), "output contract must be removed when renamed to spill");
    let spill = all.get("spill").expect("spill contract missing");
    assert!(!spill.methods.is_empty(), "spill must have a full contract, not name-only");

    let list_backends = spill.methods.get("list_backends").expect("spill.list_backends missing");
    assert_eq!(list_backends.expose, mare_kernel::contracts::Expose::Both);
    assert_eq!(list_backends.access, mare_kernel::contracts::Access::Peer);
    assert_eq!(list_backends.scope, mare_kernel::contracts::Scope::Host);

    for (name, expected_access) in [
        ("save", mare_kernel::contracts::Access::Primary),
        ("read", mare_kernel::contracts::Access::Peer),
        ("delete", mare_kernel::contracts::Access::Primary),
    ] {
        let method = spill.methods.get(name).unwrap_or_else(|| panic!("spill.{name} missing"));
        assert_eq!(method.expose, mare_kernel::contracts::Expose::Both, "{name}");
        assert_eq!(method.access, expected_access, "{name}");
        assert_eq!(method.scope, mare_kernel::contracts::Scope::Session, "{name}");
    }

    for name in ["register", "save_owned", "save_bytes", "read_owned", "read_bytes", "delete_owned"] {
        let method = spill.methods.get(name).unwrap_or_else(|| panic!("spill.{name} missing"));
        assert_eq!(method.expose, mare_kernel::contracts::Expose::Lua, "{name}");
        assert!(!method.access_declared, "local-only {name} must not declare access");
        if name == "register" {
            assert!(method.registration);
        }
    }

    let derived_methods = derived();
    for name in ["spill.list_backends", "spill.save", "spill.read", "spill.delete"] {
        assert!(derived_methods.contains_key(name), "{name} must be derived from contracts");
    }
    assert!(!derived_methods.keys().any(|k| k.starts_with("output.")), "derived methods must not contain output.*");

    let proto_schema = mare_protocol::schema();
    let proto_methods = proto_schema["methods"].as_object().unwrap();
    assert!(!proto_methods.keys().any(|k| k.starts_with("output.")), "output.* must leave mare-protocol schema");
}

/// B13a (`web` non-callback methods): `web` has a full contract in `contracts/web.lua` with
/// `web.{list_providers,search,fetch}` derived from it, `web.{providers,selection}` removed from
/// both contracts and `mare-protocol`, and `register_{search,fetch}` kept Lua-only until B13b.
#[test]
fn web_contract_is_full_and_derived() {
    let all = contracts();
    let web = all.get("web").expect("web missing from service contracts");
    assert!(!web.methods.is_empty(), "web must have a full contract, not name-only");

    let list_providers = web.methods.get("list_providers").expect("web.list_providers missing from contract");
    assert_eq!(list_providers.expose, mare_kernel::contracts::Expose::Both);
    assert_eq!(list_providers.access, mare_kernel::contracts::Access::Peer);

    for call_method in ["search", "fetch"] {
        let spec = web.methods.get(call_method).unwrap_or_else(|| panic!("web.{call_method} missing from contract"));
        assert_eq!(spec.expose, mare_kernel::contracts::Expose::Both);
        assert_eq!(spec.access, mare_kernel::contracts::Access::Peer);
        assert!(spec.confined, "web.{call_method} must run confined");
    }

    for reg_method in ["register_search", "register_fetch"] {
        let spec = web.methods.get(reg_method).unwrap_or_else(|| panic!("web.{reg_method} missing from contract"));
        assert_eq!(spec.expose, mare_kernel::contracts::Expose::Both);
        assert_eq!(spec.access, mare_kernel::contracts::Access::Peer);
        assert!(spec.registration);
        assert!(!spec.remote_callbacks.is_empty(), "web.{reg_method} must declare callback schemas");
    }

    let derived_methods = derived();
    for m in ["web.list_providers", "web.search", "web.fetch", "web.register_search", "web.register_fetch"] {
        assert!(derived_methods.contains_key(m), "{m} must be derived from contracts");
    }
    for old in ["web.providers", "web.selection", "web.register", "web.unregister"] {
        assert!(!derived_methods.contains_key(old), "{old} must not exist in derived contracts");
    }

    let ui = all.get("ui").expect("ui missing from service contracts");
    for ui_reg in ["register_entry_renderer", "register_markdown_transform"] {
        let spec = ui.methods.get(ui_reg).unwrap_or_else(|| panic!("ui.{ui_reg} missing from contract"));
        assert_eq!(spec.expose, mare_kernel::contracts::Expose::Both);
        assert_eq!(spec.access, mare_kernel::contracts::Access::Peer);
        assert!(spec.registration);
        assert!(!spec.remote_callbacks.is_empty(), "ui.{ui_reg} must declare callback schemas");
        assert!(derived_methods.contains_key(&format!("ui.{ui_reg}")));
    }

    let proto_schema = mare_protocol::schema();
    let proto_methods = proto_schema["methods"].as_object().unwrap();
    let proto_callbacks = proto_schema["callbacks"].as_object().unwrap();
    for removed in [
        "web.providers",
        "web.selection",
        "web.search",
        "web.fetch",
        "web.register",
        "web.unregister",
        "entry.renderer",
        "markdown.register_transform",
    ] {
        assert!(!proto_methods.contains_key(removed), "{removed} must leave mare-protocol schema");
    }
    for removed_cb in ["web.call", "entry.render", "markdown.transform_call"] {
        assert!(!proto_callbacks.contains_key(removed_cb), "{removed_cb} must leave mare-protocol callbacks");
    }
}

#[test]
fn message_contract_is_full_and_derived() {
    let all = contracts();
    let msg = all.get("message").expect("message contract missing");
    assert!(!msg.methods.is_empty(), "message must have a full contract, not name-only");
    assert!(!msg.methods.contains_key("types"), "legacy message.types must be renamed to message.list_types");
    assert!(!msg.methods.contains_key("unregister_type"), "by-name unregister_type must be removed");

    let list_types = msg.methods.get("list_types").expect("message.list_types missing");
    assert_eq!(list_types.expose, mare_kernel::contracts::Expose::Both);
    assert_eq!(list_types.access, mare_kernel::contracts::Access::Peer);
    assert_eq!(list_types.scope, mare_kernel::contracts::Scope::Host);

    let append = msg.methods.get("append").expect("message.append missing");
    assert_eq!(append.expose, mare_kernel::contracts::Expose::Both);
    assert_eq!(append.access, mare_kernel::contracts::Access::Peer);
    assert_eq!(append.scope, mare_kernel::contracts::Scope::Session);

    let reg = msg.methods.get("register_type").expect("message.register_type missing");
    assert_eq!(reg.expose, mare_kernel::contracts::Expose::Both);
    assert_eq!(reg.access, mare_kernel::contracts::Access::Peer);
    assert_eq!(reg.scope, mare_kernel::contracts::Scope::Host);
    assert!(reg.registration);
    assert!(reg.remote_callbacks.contains_key("validate"));
    assert!(reg.remote_callbacks.contains_key("render"));

    let get_type = msg.methods.get("get_type").expect("message.get_type missing");
    assert_eq!(get_type.expose, mare_kernel::contracts::Expose::Lua);

    let derived_methods = derived();
    for name in ["message.list_types", "message.append", "message.register_type"] {
        assert!(derived_methods.contains_key(name), "{name} must be derived from contracts");
    }
    assert!(!derived_methods.contains_key("message.types"), "legacy message.types must not exist");

    let proto_schema = mare_protocol::schema();
    let proto_methods = proto_schema["methods"].as_object().unwrap();
    assert!(!proto_methods.keys().any(|k| k.starts_with("message.")), "message.* must leave mare-protocol schema");
}

#[tokio::test]
async fn proc_contract_is_full_and_lua_only() {
    let contracts = contracts();
    let contract = contracts.get("proc").expect("`proc` contract must be registered");
    assert!(!contract.methods.is_empty(), "`proc` must have a full contract, not name-only");
    let names: BTreeSet<&str> = contract.methods.keys().map(String::as_str).collect();
    assert_eq!(names, BTreeSet::from(["kill", "resize", "spawn", "write"]), "proc methods mismatch");
    for (name, spec) in &contract.methods {
        assert_eq!(
            spec.expose,
            mare_kernel::contracts::Expose::Lua,
            "proc.{name} must default to expose = \"lua\" (never remote)"
        );
        assert!(!spec.remote(), "proc.{name} must not be exposed to remote RPC");
    }
    let derived = derived();
    for m in [
        "proc.spawn",
        "proc.write",
        "proc.resize",
        "proc.kill",
        "process.spawn",
        "process.write",
        "process.resize",
        "process.kill",
    ] {
        assert!(!derived.contains_key(m), "`{m}` must not be derived for RPC");
    }
    local(async {
        let env = TestEnv::new().await;
        let host = env.host().builtins(&["proc"]).faux(json!([])).build().await;
        assert!(host.kernel.service("proc").is_some(), "built-in `proc` service must be provided");
        host.shutdown().await;
    })
    .await;
}

fn walk_schema_properties(schema: &Value, f: &mut impl FnMut(&str, &Value)) {
    let Some(obj) = schema.as_object() else { return };
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        for (name, prop_schema) in props {
            f(name, prop_schema);
            walk_schema_properties(prop_schema, f);
        }
    }
    if let Some(items) = obj.get("items") {
        walk_schema_properties(items, f);
    }
    if let Some(addl) = obj.get("additionalProperties") {
        walk_schema_properties(addl, f);
    }
    for key in ["oneOf", "anyOf", "allOf"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for item in arr {
                walk_schema_properties(item, f);
            }
        }
    }
}

fn is_schema_type(schema: &Value, expected: &str) -> bool {
    match schema.get("type") {
        Some(Value::String(s)) => s == expected,
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(expected)),
        _ => false,
    }
}

fn check_exempt_set(kind: &str, observed: BTreeSet<String>, exempt: &[&str], problems: &mut Vec<String>) {
    let exempt_set: BTreeSet<String> = exempt.iter().map(|s| (*s).to_owned()).collect();
    for item in observed.difference(&exempt_set) {
        problems.push(format!("[{kind}] unexempted violation: `{item}`"));
    }
    for stale in exempt_set.difference(&observed) {
        problems.push(format!("[{kind}] stale exemption (violation already removed): `{stale}`"));
    }
}

/// V-batch invariants (`handoff/api-unification.md` §4 & SPEC §5.8.1):
/// Every legacy exemption list is strictly shrink-only — removing a violation requires
/// removing its exemption in the same change, and no new violation can enter.
#[test]
fn contract_vocabulary_and_shape_invariants() {
    use mare_kernel::contracts::Scope;

    const BANNED_BOOL_RESULT_PROPS: &[&str] = &["ok", "cancelled", "killed", "delivered", "removed", "stopped"];
    const WORK_STATUS_VOCAB: &[&str] = &["running", "completed", "failed", "cancelled", "interrupted"];
    const COMPACT_RUN_RESULTS: &[&str] = &["compacted", "nothing_to_compact", "unchanged", "summarized"];
    const BANNED_METHOD_NAMES: &[&str] = &[
        "spawn",
        "open",
        "kill",
        "abort",
        "abort_turn",
        "halt",
        "remove",
        "queue_remove",
        "remove_owned",
        "forget",
        "terminate",
        "override",
        "markdown_document",
        "markdown_snapshot",
        "markdown_cancel",
        "markdown_forget",
        "open_transcript",
    ];
    // Verbs permitted on remote methods (`api-unification.md` §2.3 + current domain operations).
    const ALLOWED_REMOTE_VERBS: &[&str] = &[
        "list",
        "get",
        "search",
        "read",
        "create",
        "load",
        "start",
        "wait",
        "update",
        "set",
        "cancel",
        "close",
        "delete",
        "install",
        "uninstall",
        "register",
        "run",
        "watch",
        "subscribe",
        "render",
        "invalidate",
        "reset",
        "run",
        "status",
        "catalog",
        "background",
        "send",
        "signal",
        "resize",
        "steer",
        "prompt",
        "continue",
        "save",
        "write",
        "stat",
        "append",
        "login",
        "logout",
        "connect",
        "reconnect",
        "list_servers",
        "list_tools",
        "list_resources",
        "list_prompts",
        "read_resource",
        "get_prompt",
        "list_models",
        "list_providers",
        "get_model",
        "set_model",
        "set_effort",
        "list_types",
        "list_backends",
        "list_markdown_presenters",
        "transform_markdown",
        "select",
        "preview",
        "cancel_preview",
        "fetch",
        "archive",
        "unarchive",
        "label_item",
        "providers",
        "call",
        "queue_list",
        "queue_clear",
    ];
    const EXPECTED_CONFINED: &[&str] =
        &["fs.list", "fs.read", "fs.stat", "fs.watch", "fs.write", "web.fetch", "web.search"];

    // --- Shrink-only exemption lists (cleared per migrated domain) ---
    const EXEMPT_BOOL_RESULT: &[&str] = &[];
    const EXEMPT_NEXT_CURSOR: &[&str] = &[];
    const EXEMPT_LIST_DATA: &[&str] = &[];
    const EXEMPT_ID_OR_HANDLE: &[&str] = &[];
    const EXEMPT_NON_STRING_CURSOR: &[&str] = &[];
    const EXEMPT_METHOD_VERB: &[&str] = &[
        "session.add_record",
        "session.fork",
        "session.rewind",
        "session.snapshot",
        "session.trace",
        "session.trace_item",
    ];
    const EXEMPT_STATUS_ENUM: &[&str] = &[
        "baseline.read",
        "session.create",
        "session.fork",
        "session.get",
        "session.list",
        "session.load",
        "session.rewind",
        "session.snapshot",
        "session.update",
    ];
    const EXEMPT_CORE_ERROR_COLLISION: &[&str] = &[];
    const EXEMPT_REMOTE_OPTIONAL: &[&str] = &[];
    const EXEMPT_SESSION_SCOPE: &[&str] = &[];
    const EXEMPT_LOCAL_ACCESS: &[&str] = &[];

    let mut obs_bool_result = BTreeSet::new();
    let mut obs_next_cursor = BTreeSet::new();
    let mut obs_list_data = BTreeSet::new();
    let mut obs_id_handle = BTreeSet::new();
    let mut obs_non_str_cursor = BTreeSet::new();
    let mut obs_verb = BTreeSet::new();
    let mut obs_status_enum = BTreeSet::new();
    let mut obs_core_err = BTreeSet::new();
    let mut obs_remote_opt = BTreeSet::new();
    let mut obs_session_scope = BTreeSet::new();
    let mut obs_local_access = BTreeSet::new();
    let mut obs_confined = BTreeSet::new();

    for (service, contract) in contracts() {
        for err_name in contract.errors.keys() {
            if mare_shared::errors::is_core(err_name) {
                obs_core_err.insert(format!("{service}.{err_name}"));
            }
        }
        for (method, spec) in &contract.methods {
            let fq = format!("{service}.{method}");

            if spec.confined {
                obs_confined.insert(fq.clone());
            }
            if !spec.remote() && spec.access_declared {
                obs_local_access.insert(fq.clone());
            }
            if spec.remote() && spec.optional {
                obs_remote_opt.insert(fq.clone());
            }

            // Rule 1: forbidden boolean result fields
            let mut has_bad_bool = false;
            walk_schema_properties(&spec.result, &mut |prop, prop_schema| {
                if BANNED_BOOL_RESULT_PROPS.contains(&prop) && is_schema_type(prop_schema, "boolean") {
                    has_bad_bool = true;
                }
            });
            if has_bad_bool {
                obs_bool_result.insert(fq.clone());
            }

            // Rule 2: pagination next_cursor iff cursor+limit; list*/search* must have array data
            if spec.remote() || spec.typed {
                let result_props = spec.result.get("properties").and_then(Value::as_object);
                let params_props = spec.params.get("properties").and_then(Value::as_object);
                let has_next_cursor = result_props.is_some_and(|p| p.contains_key("next_cursor"));
                let has_cursor_and_limit =
                    params_props.is_some_and(|p| p.contains_key("cursor") && p.contains_key("limit"));
                if has_next_cursor != has_cursor_and_limit && fq != "query.call" {
                    obs_next_cursor.insert(fq.clone());
                }
                if method == "list" || method.starts_with("list_") || method.starts_with("search") {
                    let has_data_arr =
                        result_props.and_then(|p| p.get("data")).is_some_and(|d| is_schema_type(d, "array"));
                    if !has_data_arr {
                        obs_list_data.insert(fq.clone());
                    }
                }
            }

            // Rule 3: no `id` or `handle` property; `cursor`/`next_cursor` must be string
            let mut has_id_handle = false;
            let mut has_non_str_cursor = false;
            for root in [&spec.params, &spec.result] {
                walk_schema_properties(root, &mut |prop, prop_schema| {
                    if matches!(prop, "id" | "handle") {
                        has_id_handle = true;
                    }
                    if matches!(prop, "cursor" | "next_cursor") && !is_schema_type(prop_schema, "string") {
                        has_non_str_cursor = true;
                    }
                });
            }
            if has_id_handle {
                obs_id_handle.insert(fq.clone());
            }
            if has_non_str_cursor {
                obs_non_str_cursor.insert(fq.clone());
            }

            // Rule 4: verbs and status enums
            let proc_exception = service == "proc" && matches!(method.as_str(), "spawn" | "kill");
            if !proc_exception {
                if BANNED_METHOD_NAMES.contains(&method.as_str()) {
                    obs_verb.insert(fq.clone());
                } else if spec.remote()
                    && !ALLOWED_REMOTE_VERBS.contains(&method.as_str())
                    && !method.split('_').next().is_some_and(|v| ALLOWED_REMOTE_VERBS.contains(&v))
                {
                    obs_verb.insert(fq.clone());
                }
            }
            const ACCEPTED_DELIVERY_STATUS: &[&str] = &["appended", "queued", "deferred", "triggered"];
            let mut bad_status = false;
            if fq != "agent.prompt" {
                let result_statuses = if fq == "compact.run" { COMPACT_RUN_RESULTS } else { WORK_STATUS_VOCAB };
                for (root, allowed) in [(&spec.params, WORK_STATUS_VOCAB), (&spec.result, result_statuses)] {
                    walk_schema_properties(root, &mut |prop, prop_schema| {
                        if prop == "status"
                            && let Some(vals) = prop_schema.get("enum").and_then(Value::as_array)
                            && vals.iter().any(|v| {
                                !v.as_str().is_some_and(|s| {
                                    allowed.contains(&s)
                                        || (fq == "message.append" && ACCEPTED_DELIVERY_STATUS.contains(&s))
                                })
                            })
                        {
                            bad_status = true;
                        }
                    });
                }
            } else {
                // SPEC §5.8.1 explicitly specifies `agent.prompt` acceptance statuses `started | queued`.
                let st_vals = spec.result["properties"]["status"]["enum"].as_array().unwrap();
                assert_eq!(st_vals, &vec![json!("started"), json!("queued")]);
            }
            if bad_status {
                obs_status_enum.insert(fq.clone());
            }

            // Rule 7: session-scoped remote methods must declare `scope = "session"`
            let must_be_session = spec.remote()
                && (matches!(service.as_str(), "agent" | "cells" | "jobs" | "terminal" | "subagent")
                    || (service == "spill" && matches!(method.as_str(), "save" | "read" | "delete"))
                    || (service == "message" && method == "append")
                    || (service == "usage" && method == "get")
                    || (service == "compact" && method == "run")
                    || (service == "llm" && matches!(method.as_str(), "get_model" | "set_model" | "set_effort"))
                    || (service == "ui"
                        && matches!(
                            method.as_str(),
                            "render_markdown" | "get_markdown" | "cancel_markdown" | "delete_markdown"
                        ))
                    || (service == "session" && matches!(method.as_str(), "update" | "label_item")));
            if must_be_session && spec.scope != Scope::Session {
                obs_session_scope.insert(fq);
            }
        }
    }

    let mut problems = vec![];
    check_exempt_set("bool-result", obs_bool_result, EXEMPT_BOOL_RESULT, &mut problems);
    check_exempt_set("next-cursor", obs_next_cursor, EXEMPT_NEXT_CURSOR, &mut problems);
    check_exempt_set("list-data", obs_list_data, EXEMPT_LIST_DATA, &mut problems);
    check_exempt_set("id-or-handle", obs_id_handle, EXEMPT_ID_OR_HANDLE, &mut problems);
    check_exempt_set("non-string-cursor", obs_non_str_cursor, EXEMPT_NON_STRING_CURSOR, &mut problems);
    check_exempt_set("method-verb", obs_verb, EXEMPT_METHOD_VERB, &mut problems);
    check_exempt_set("status-enum", obs_status_enum, EXEMPT_STATUS_ENUM, &mut problems);
    check_exempt_set("core-error-collision", obs_core_err, EXEMPT_CORE_ERROR_COLLISION, &mut problems);
    check_exempt_set("remote-optional", obs_remote_opt, EXEMPT_REMOTE_OPTIONAL, &mut problems);
    check_exempt_set("session-scope", obs_session_scope, EXEMPT_SESSION_SCOPE, &mut problems);
    check_exempt_set("local-access", obs_local_access, EXEMPT_LOCAL_ACCESS, &mut problems);
    check_exempt_set("confined-snapshot", obs_confined, EXPECTED_CONFINED, &mut problems);

    assert!(problems.is_empty(), "API vocabulary/shape assertion failures:\n{}", problems.join("\n"));
}

#[test]
fn a1_access_unification_invariants() {
    use mare_kernel::contracts::Access;
    let all = contracts();

    let cells = all.get("cells").expect("cells contract missing");
    for (m, expected) in [
        ("start", Access::Primary),
        ("wait", Access::Primary),
        ("cancel", Access::Primary),
        ("reset", Access::Primary),
        ("list", Access::Peer),
        ("status", Access::Peer),
        ("catalog", Access::Peer),
    ] {
        assert_eq!(cells.methods[m].access, expected, "cells.{m} access mismatch");
    }

    let hooks = all.get("hooks").expect("hooks contract missing");
    assert_eq!(hooks.methods["subscribe"].access, Access::Primary, "hooks.subscribe must be primary");

    let proto = mare_protocol::schema();
    let proto_methods = proto["methods"].as_object().unwrap();
    for primary_method in ["services.register", "providers.register", "options.set", "state.compare_exchange"] {
        assert_eq!(
            proto_methods[primary_method]["access"].as_str(),
            Some("primary"),
            "{primary_method} must be primary"
        );
    }
}

#[test]
fn agent_contract_is_full_and_derived() {
    use mare_kernel::contracts::{Access, Expose, Scope};

    let all = contracts();
    let agent = all.get("agent").expect("agent contract must exist");
    assert!(agent.full, "agent must have a full contract");

    for name in [
        "prompt",
        "steer",
        "cancel",
        "continue",
        "wait",
        "get",
        "list_queue",
        "update_queued",
        "delete_queued",
        "list_messages",
    ] {
        let method = agent.methods.get(name).unwrap_or_else(|| panic!("agent.{name} missing from contract"));
        assert_eq!(method.expose, Expose::Both, "agent.{name} must be expose=both");
        assert_eq!(method.access, Access::Peer, "agent.{name} access mismatch");
        assert_eq!(method.scope, Scope::Session, "agent.{name} must be scope=session");
    }

    for spi in ["submit", "steer_input", "resume", "rewrite_queued", "messages"] {
        let method = agent.methods.get(spi).unwrap_or_else(|| panic!("agent.{spi} missing from contract"));
        assert_eq!(method.expose, Expose::Spi, "agent.{spi} must be expose=spi");
        assert!(!method.access_declared, "agent.{spi} SPI must not declare access");
    }

    for read_or_cancel in ["cancel", "get", "list_queue", "list_messages", "wait"] {
        assert_eq!(
            agent.methods[read_or_cancel].poisoned,
            Some(true),
            "agent.{read_or_cancel} must allow poisoned sessions"
        );
    }

    for removed in [
        "abort",
        "abort_turn",
        "follow_up",
        "try_prompt",
        "queued",
        "queue_list",
        "queue_remove",
        "queue_clear",
        "edit_queued",
        "move_queued",
        "state",
        "busy",
        "prompt_internal",
        "steer_internal",
        "continue_internal",
        "update_queued_internal",
        "list_messages_internal",
    ] {
        assert!(!agent.methods.contains_key(removed), "legacy agent.{removed} must be removed");
    }

    let derived_methods = derived();
    for name in [
        "agent.prompt",
        "agent.steer",
        "agent.cancel",
        "agent.continue",
        "agent.wait",
        "agent.get",
        "agent.list_queue",
        "agent.update_queued",
        "agent.delete_queued",
        "agent.list_messages",
    ] {
        assert!(derived_methods.contains_key(name), "{name} must be derived");
    }
    for removed in ["agent.abort", "agent.follow_up", "agent.try_prompt"] {
        assert!(!derived_methods.contains_key(removed), "{removed} must not be derived");
    }

    let proto_schema = mare_protocol::schema();
    let proto_methods = proto_schema["methods"].as_object().unwrap();
    for legacy in ["prompt", "prompt.try", "steer", "follow_up", "abort"] {
        assert!(!proto_methods.contains_key(legacy), "{legacy} must leave mare-protocol schema");
        assert!(!AWAITING_CONTRACT.contains(&legacy), "{legacy} must leave AWAITING_CONTRACT");
    }
}
