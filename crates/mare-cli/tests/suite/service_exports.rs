//! The public JSON surface uses the existing provider stack and caller-owned lifetimes.
use crate::common::*;
use serde_json::json;

/// Native test plugins that provide services for the tests (the native form of the old
/// the legacy provide of a name, impl and options): one plugin `p-<name>` per service name, written before the host
/// starts. `PROVIDE(name, impl, opts, parent?)` stores the spec (methods `function(self, caller, ...)`
/// as before, `opts.contract`, an optional parent class) in `mare._specs` and re-applies that plugin
/// (admission needs a running owner, which a plugin's apply has); it raises when nothing was
/// published and returns the native service fiber's disposer.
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
        return mare._handles[spec].dispose
    end
"#;

fn svc_plugin_source(name: &str) -> String {
    format!(
        r#"return {{ name = "p-{name}", apply = function(ctx)
  local spec = (mare._specs or {{}})["{name}"]
  if not spec then return end
  local Class = require("cordis").class("P_{name}", spec.parent or mare.Service)
  function Class:constructor(c)
    Class.super.constructor(self, c, "{name}", spec.opts and {{ contract = spec.opts.contract }} or nil)
  end
  for k, v in pairs(spec.impl) do Class[k] = function(self, ...) return v(self, self.ctx, ...) end end
  mare._handles = mare._handles or {{}}
  mare._handles[spec] = ctx:plugin(Class)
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

/// Install `PROVIDE`.
async fn svc(host: &mare_host::Host) {
    exec(host, SVC_LUA).await;
}

/// A caller of the JSON export surface with its own owner record (`<root>` / `root`: what a root
/// Ctx was, without the userdata; `dispose_ctx(owner)` releases what it holds). Its
/// `call_service(name, method, args, opts)` goes through `Kernel::call_export_from_lua`, the one
/// Lua-side conversion, and raises the call's mare.Error value as the old Ctx method did.
fn json_caller_as_owner(host: &mare_host::Host) -> (mlua::Table, u64) {
    let owner = host.kernel.open_owner("<root>", "root").unwrap();
    let kernel = host.kernel.clone();
    let raw = host
        .lua()
        .create_async_function(
            move |_, (name, method, args, opts): (String, String, mlua::Value, Option<mlua::Table>)| {
                let kernel = kernel.clone();
                async move { kernel.call_export_from_lua(owner, &name, &method, args, opts).await }
            },
        )
        .unwrap();
    let caller: mlua::Table = host
        .lua()
        .load(
            r#"local raw = ...
            return { call_service = function(_, name, method, args, opts)
                local ok, value = raw(name, method, args, opts)
                if not ok then error(value, 2) end
                return value
            end }"#,
        )
        .call(raw)
        .unwrap();
    (caller, owner)
}

/// Install the JSON caller `RC` (its own owner record).
fn json_caller(host: &mare_host::Host) {
    let (caller, _) = json_caller_as_owner(host);
    global(host, "RC", caller);
}

/// A provider's exports are derived once per contract and shared by the next provider of the same
/// contract (every reload re-provides every service): a provider of the same name under another
/// contract gets its own derivation, so its schema, not the earlier one, checks the calls.
#[tokio::test]
async fn a_new_contract_under_a_name_is_derived_again() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["derive-probe"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        exec(
            &host,
            r#"
            CONTRACT = function(kind)
                return {contract = {methods = {
                    f = {doc = 'f', expose = 'both', order = {'x'}, result = {type = 'string'},
                        params = {type = 'object', properties = {x = {type = kind}}, required = {'x'},
                            additionalProperties = false}}}}}
            end
            PROVIDE('derive-probe', {f = function(_, _, x) return type(x) end}, CONTRACT('string'))
            assert(RC:call_service('derive-probe', 'f', {x = 'a'}) == 'string')
            assert(not pcall(RC.call_service, RC, 'derive-probe', 'f', {x = 1}))
            -- the next start of the provider plugin declares the other contract
            mare._specs['derive-probe'].opts = CONTRACT('number')
        "#,
        )
        .await;
        let before = host.kernel.derived_exports_id("derive-probe");
        // one full reload: the old derivation is still cached (the reload hold keeps it) when the
        // provider comes back under the new contract
        host.reload_all().await.unwrap();
        let after = host.kernel.derived_exports_id("derive-probe");
        exec(
            &host,
            r#"
            assert(RC:call_service('derive-probe', 'f', {x = 1}) == 'number', 'the earlier contract still checks the calls')
            assert(not pcall(RC.call_service, RC, 'derive-probe', 'f', {x = 'a'}))
        "#,
        )
        .await;
        host.shutdown().await;
        assert!(before.is_some() && after.is_some() && before != after, "the new contract got its own derivation");
    })
    .await
}

/// The derived exports follow the providers: a name nobody provides any more drops its entry, so a
/// client registering and unregistering services leaves the cache where it was, while a full reload
/// (which withdraws and provides every service again) keeps the entries it reuses.
#[tokio::test]
async fn derived_exports_go_with_the_last_provider_of_a_name_and_stay_through_a_reload() {
    local(async {
        let env = TestEnv::new().await;
        let names: Vec<String> =
            std::iter::once("churn-same".to_string()).chain((1..=10).map(|i| format!("churn-{i}"))).collect();
        svc_plugins(&env, &names.iter().map(String::as_str).collect::<Vec<_>>());
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        let base = host.kernel.derived_exports_len();
        assert!(base > 0, "the built-in services' exports are derived");
        exec(
            &host,
            r#"
            local function provide(name)
                return PROVIDE(name, {f = function() return 'ok' end}, {contract = {methods = {
                    f = {doc = 'f', expose = 'both', result = {type = 'string'}}}}})
            end
            -- the disposer starts the service fiber's dispose: wait for it (the withdraw is its end)
            local function gone(remove)
                local done = remove()
                if done and done.await then done:await() end
            end
            for _ = 1, 10 do gone(provide('churn-same')) end
            for i = 1, 10 do gone(provide('churn-' .. i)) end
            -- the probe plugins provide nothing on their next start (the reload below)
            mare._specs = {}
        "#,
        )
        .await;
        let after_churn = host.kernel.derived_exports_len();
        let llm = host.kernel.derived_exports_id("llm");
        host.reload_all().await.unwrap();
        let after_reload = host.kernel.derived_exports_len();
        let llm_after = host.kernel.derived_exports_id("llm");
        host.shutdown().await;
        assert_eq!(after_churn, base, "names without a provider kept their derived exports");
        assert_eq!(after_reload, base, "a reload dropped or added entries");
        assert!(llm.is_some() && llm == llm_after, "a reload derived llm's exports again instead of reusing them");
    })
    .await
}

/// Review a-reload2 (should-fix): an admission refused after the exports were derived (the
/// implementation lacks a required method) keeps no derivation: the cache is written when the
/// provider registers.
#[tokio::test]
async fn a_refused_admission_keeps_no_derived_exports() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&dir).unwrap();
        // outside any reload (a reload's end sweeps names left without a provider): a plugin whose
        // service lacks a method its contract requires, refused at startup
        std::fs::write(
            dir.join("refused-probe.lua"),
            r#"return { name = "refused-probe", provide = { "refused-probe" }, apply = function(ctx)
  local S = require("cordis").class("RefusedProbe", mare.Service)
  function S:constructor(c) S.super.constructor(self, c, "refused-probe", { contract = { methods = {
    run = { doc = "r", expose = "both", result = { type = "string" } },
    other = { doc = "o", expose = "both", result = { type = "string" } } } } }) end
  function S:other() return "x" end
  ctx:plugin(S)
end }"#,
        )
        .unwrap();
        let host = mare_host::Host::new(env.host().user_plugins().faux(json!([])).opts).await.unwrap();
        let problems = host.kernel.problems().join("\n");
        let kept = host.kernel.derived_exports_id("refused-probe");
        host.shutdown().await;
        assert!(problems.contains("run"), "the admission is refused for the missing method: {problems}");
        assert_eq!(kept, None, "a refused admission left its derived exports");
    })
    .await
}

/// A name a reload leaves without a provider (the plugin's new definition no longer provides it)
/// drops its derived exports when the reload ends.
#[tokio::test]
async fn a_name_a_reload_leaves_without_a_provider_drops_its_derived_exports() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.home.path().join("config/plugins");
        std::fs::create_dir_all(&dir).unwrap();
        let plugin = dir.join("sweep-probe.lua");
        std::fs::write(
            &plugin,
            r#"return { name = "sweep-probe", apply = function(ctx)
  local S = require("cordis").class("SweepSvc", mare.Service)
  function S:constructor(c) S.super.constructor(self, c, "sweep-svc", { contract = { methods = {
    f = { doc = "f", expose = "both", result = { type = "string" } } } } }) end
  function S:f() return "ok" end
  ctx:plugin(S)
end }"#,
        )
        .unwrap();
        let host = env.host().user_plugins().faux(json!([])).build().await;
        let before = host.kernel.derived_exports_id("sweep-svc");
        std::fs::write(&plugin, r#"return { name = "sweep-probe", apply = function(ctx) end }"#).unwrap();
        host.reload_all().await.unwrap();
        let after = host.kernel.derived_exports_id("sweep-svc");
        host.shutdown().await;
        assert!(before.is_some(), "the plugin's service was derived");
        assert_eq!(after, None, "a name without a provider after the reload kept its derived exports");
    })
    .await
}

#[tokio::test]
async fn service_exports_validate_arguments_results_and_exact_registration_disposal() {
    local(async {
        let env=TestEnv::new().await;
        svc_plugins(&env, &["bad-export", "bad-result", "export-probe", "lua-only", "shape-probe", "unmapped"]);
        let host=env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        exec(&host,r#"
            CALLS=0
            local function echo_contract()
                return {methods={echo={doc='echo',expose='both',
                    params={type='object',properties={text={type='string'}},required={'text'},additionalProperties=false},
                    order={'text'},result={type='string'}}}}
            end
            local function provide(value)
                return PROVIDE('export-probe',{echo=function(_,caller,text)
                    -- the handler gets the provider's own fiber as its calling ctx (the p-export-probe plugin's service fiber)
                    local who=require('mare_lib').caller_name(caller)
                    assert(who=='P_export-probe', tostring(who));CALLS=CALLS+1;return value..text
                end},{contract=echo_contract()})
            end
            REMOVE_OLD=provide('old:')
            local old_handle = (mare._handles or {})[mare._specs['export-probe']]
            assert(old_handle and rawequal(REMOVE_OLD, old_handle.dispose), 'the remover is not the native registration disposer')
            assert(RC:call_service('export-probe','echo',{text='one'})=='old:one')
            assert(not pcall(RC.call_service,RC,'export-probe','echo',{text=42}))
            assert(not pcall(RC.call_service,RC,'export-probe','echo',{text='one',unknown=true}))
            assert(not pcall(RC.call_service,RC,'export-probe','_hidden',{}))
            local cancelled=mare.task.token();cancelled:cancel()
            assert(not pcall(RC.call_service,RC,'export-probe','echo',{text='cancelled'},{cancel=cancelled}))
            assert(CALLS==1,'invalid or cancelled input reached the handler')
            -- the remover is the registration's effect disposer (SPEC 5.8.1, ck2-interface §14.x):
            -- idempotent — calling it again is no error and does nothing more — and the provider is
            -- gone after the first call. Native disposal is asynchronous (upstream Cordis yields a tick
            -- before tearing down, fiber.lua:730; dsh awaits provider.dispose(),
            -- loader-volatile-update.spec.ts:164): await the disposer (its `await`) before asserting
            REMOVE_OLD(); REMOVE_OLD(); REMOVE_OLD:await()
            assert(not pcall(RC.call_service,RC,'export-probe','echo',{text='gone'}),'a removed provider still answers')
            REMOVE_NEW=provide('new:')
            REMOVE_OLD(); REMOVE_OLD:await()
            assert(RC:call_service('export-probe','echo',{text='two'})=='new:two','an old remover touched the new provider')
            assert(not pcall(PROVIDE,'bad-export',{echo=function()end},{contract={methods={
                echo={doc='bad',expose='both',params={type='object',unknownKeyword=true},result={}}}}}))
            assert(C.cordis:get('bad-export')==nil,'failed declaration published a provider')
            -- every parameter maps to one Lua argument; an unmapped one is refused at declaration
            assert(not pcall(PROVIDE,'unmapped',{f=function()end},{contract={methods={f={doc='f',expose='both',
                params={type='object',properties={a={type='string'}},additionalProperties=false},result={}}}}}))
            -- lua-only methods are not reachable as JSON
            local lua_only=PROVIDE('lua-only',{f=function()return 1 end},{contract={methods={f={doc='f'}}}})
            assert(not pcall(RC.call_service,RC,'lua-only','f',{}))
            assert(lua_only())
            local remove=PROVIDE('bad-result',{get=function()return 'wrong' end},{contract={methods={
                get={doc='get',expose='both',result={type='integer'}}}}})
            assert(not pcall(RC.call_service,RC,'bad-result','get',{}))
            -- trailing opts, nil+message as an error, nothing as {}, registrations as ids
            local released=false
            local remove_shape=PROVIDE('shape-probe',{
                opts=function(_,_,a,o)return {a=a,b=o and o.b or 'none'} end,
                fail=function()return nil,'expected failure' end,
                void=function()end,
                reg=function()return function()released=true end end,
            },{contract={methods={
                opts={doc='o',expose='both',params={type='object',properties={a={type='string'},b={type='string'}},required={'a'},additionalProperties=false},
                    order={'a','...'},result={type='object'}},
                fail={doc='f',expose='both',result={type='object'}},
                void={doc='v',expose='both',result={type='object',additionalProperties=false}},
                reg={doc='r',expose='both',registration=true},
            }}})
            local o=RC:call_service('shape-probe','opts',{a='x',b='y'})
            assert(o.a=='x' and o.b=='y')
            assert(RC:call_service('shape-probe','opts',{a='x'}).b=='none')
            -- nil + a plain message is an error; undeclared, it is `internal` (in-process callers
            -- also see the original; RPC callers do not, see errors_rpc.py)
            local ok,err=pcall(RC.call_service,RC,'shape-probe','fail',{})
            -- (ctx:call_service raises the error as a value printing `code: message`)
            -- (native: the guard wraps the message twice, `internal: shape-probe.fail failed: shape-probe.fail failed: expected failure`)
            assert(not ok and tostring(err):find('internal: shape-probe.fail failed:',1,true) and tostring(err):find('expected failure',1,true),tostring(err))
            assert(next(RC:call_service('shape-probe','void',{}))==nil)
            local reg=RC:call_service('shape-probe','reg',{})
            assert(type(reg.registration_id)=='string' and not released)
            assert(remove_shape())
            assert(remove() and REMOVE_NEW())
        "#).await;
        host.shutdown().await;
    }).await
}

#[tokio::test]
/// Withdrawing a provider closes its in-flight calls (their `<close>` runs once, in the caller's
/// execution context) and nothing falls back: with one slot per name (CK-2) the name has no
/// provider until one provides it again.
async fn withdrawing_a_service_closes_in_flight_calls_and_nothing_falls_back() {
    local(async {
        let env=TestEnv::new().await;
        svc_plugins(&env, &["withdraw-probe"]);let host=env.host().user_plugins().faux(json!([])).build().await;expose(&host);
        svc(&host).await;
        json_caller(&host);
        exec(&host,r#"
            OPTIONS={contract={methods={get={doc='get',expose='both',result={type='integer'}}}}}
            CLOSED=0;STARTED=false
            REMOVE=PROVIDE('withdraw-probe',{get=function()
                local guard <close> = setmetatable({},{__close=function()
                    assert(mare.exec.current().call_id=='cancel-context','close lost its caller context')
                    CLOSED=CLOSED+1
                end})
                STARTED=true;mare.task.sleep(10000);return 2
            end},OPTIONS)
        "#).await;
        let function=host.lua().load("return mare.exec.run({tool='service-close',call_id='cancel-context'},function()return RC:call_service('withdraw-probe','get',{})end)").into_function().unwrap();
        let call=function.call_async::<mlua::Value>(());tokio::pin!(call);
        tokio::time::timeout(std::time::Duration::from_secs(5),async {
            tokio::select! {
                result=&mut call=>panic!("service call completed before withdrawal: {result:?}"),
                _=async {while !eval::<bool>(&host,"return STARTED").await {tokio::task::yield_now().await;}}=>{}
            }
        }).await.unwrap();
        exec(&host,"assert(REMOVE())").await;
        assert!(call.await.is_err());
        exec(&host,r#"
            assert(CLOSED==1)
            assert(not pcall(RC.call_service,RC,'withdraw-probe','get',{}),'something fell back after the withdrawal')
            local again=PROVIDE('withdraw-probe',{get=function()return 1 end},OPTIONS)
            assert(RC:call_service('withdraw-probe','get',{})==1);assert(again())
        "#).await;
        host.shutdown().await;
    }).await
}

#[tokio::test]
async fn exported_handlers_keep_the_callers_execution_context() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["context-probe"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        exec(
            &host,
            r#"
            local remove=PROVIDE('context-probe',{get=function()
                local current=mare.exec.current();return current and current.call_id or 'missing'
            end},{contract={methods={get={doc='get',expose='both',result={type='string'}}}}})
            local result=mare.exec.run({tool='context-test',call_id='bound-call'},function()
                return RC:call_service('context-probe','get',{})
            end)
            assert(result=='bound-call','generic service invocation dropped its execution context')
            assert(remove())
        "#,
        )
        .await;
        host.shutdown().await;
    })
    .await
}

/// Lua callers meet the same contract as JSON callers; explicit nil is never success; JSON
/// registrations are released by the kernel with their owner and a failed release is retryable.
#[tokio::test]
async fn lua_proxies_registrations_and_results_follow_the_contract() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["guard-probe"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        let (owner, owner_id) = json_caller_as_owner(&host);
        global(&host, "OWNER", owner);
        exec(
            &host,
            r#"
            RELEASED, FAIL_ONCE, FAILS = 0, true, 2
            REMOVE = PROVIDE('guard-probe', {
                pick = function(_, _, name, opts) return {name = name, save = opts and opts.save or false} end,
                none = function() return nil end,
                remote = function() return {} end,
                reg = function() return function()
                    if FAILS > 0 then FAILS = FAILS - 1; FAIL_ONCE = false; error('release failed') end
                    RELEASED = RELEASED + 1
                end end,
            }, {contract = {methods = {
                pick = {doc = 'p', expose = 'both', order = {'name', '...'}, result = {type = 'object'},
                    params = {type = 'object', properties = {name = {type = 'string'}, save = {type = 'boolean'}},
                        required = {'name'}, additionalProperties = false}},
                none = {doc = 'n', expose = 'both', result = {type = 'object'}},
                remote = {doc = 'r', expose = 'remote', result = {type = 'object'}},
                reg = {doc = 'g', expose = 'both', registration = true},
            }}})
            local probe = C.cordis:get('guard-probe')
            assert(probe:pick('dark', {save = true}).save == true)
            -- the Lua proxy validates like RPC: wrong option types never reach the provider
            assert(not pcall(probe.pick, probe, 'dark', {save = 'yes'}))
            assert(not pcall(probe.pick, probe, 12))
            assert(not pcall(probe.pick, probe, 'dark', {name = 'other'}), 'opts may not override a positional')
            -- explicit nil is an error on both paths, not {}
            local _, lua_nil = pcall(probe.none, probe)
            local _, json_nil = pcall(RC.call_service, RC, 'guard-probe', 'none', {})
            assert(lua_nil.code == 'invalid_result' and json_nil.code == 'invalid_result', tostring(lua_nil) .. ' / ' .. tostring(json_nil))
            -- a JSON caller's registration is held by the kernel for its owner
            HELD = OWNER:call_service('guard-probe', 'reg', {}).registration_id
        "#,
        )
        .await;
        // another owner record as the JSON caller (release_registration is the kernel's per-owner
        // release, the RPC path) cannot release OWNER's registration while it is live: a lookup
        // across owners would find it here (a-step3 #2)
        let (caller, caller_id) = json_caller_as_owner(&host);
        global(&host, "RC", caller);
        let id: String = eval(&host, "return HELD").await;
        assert!(!host.kernel.release_registration(caller_id, &id).await.unwrap(), "foreign id is not released");
        assert!(eval::<bool>(&host, "return FAIL_ONCE").await, "the foreign release ran OWNER's disposer");
        host.kernel.dispose_ctx(owner_id).await;
        assert!(!eval::<bool>(&host, "return FAIL_ONCE").await, "disposing the owner did not call its disposer");
        // failed at disposal and at the immediate retry: kept pending, not dropped
        assert_eq!(eval::<i64>(&host, "return RELEASED").await, 0, "both attempts failed");
        // the failed release is kept and retried: the resource is released in the end
        assert_eq!(host.kernel.retry_releases().await, 0, "nothing left pending after the retry");
        assert_eq!(eval::<i64>(&host, "return RELEASED").await, 1, "the registration was finally released");
        exec(&host, "RELEASED = 0").await;
        // a held registration survives a failed release and can be released again
        exec(&host, "FAILS = 1; HELD2 = RC:call_service('guard-probe', 'reg', {}).registration_id").await;
        let held: String = eval(&host, "return HELD2").await;
        assert!(host.kernel.release_registration(caller_id, &held).await.is_err(), "the disposer failed");
        assert!(host.kernel.release_registration(caller_id, &held).await.unwrap(), "the handle stayed for a retry");
        assert!(!host.kernel.release_registration(caller_id, &held).await.unwrap(), "released once");
        assert_eq!(eval::<i64>(&host, "return RELEASED").await, 1);
        exec(&host, "assert(REMOVE())").await;
        host.shutdown().await;
    })
    .await
}

/// A method the contract exposes to remote callers only is not Lua API: a Lua caller is refused.
/// It was part of lua_proxies_registrations_and_results_follow_the_contract; on a native
/// mare.Service the class method is reachable from Lua.
#[tokio::test]
async fn remote_only_methods_are_not_lua_api() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["remote-probe"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        exec(
            &host,
            r#"
            PROVIDE('remote-probe', { remote = function() return { from = 'remote' } end },
                { contract = { methods = { remote = { doc = 'r', expose = 'remote', result = { type = 'object' } } } } })
            local probe = C.cordis:get('remote-probe')
            local ok, e = pcall(probe.remote, probe)
            assert(not ok and e.code == 'method_not_found', 'remote-only methods are not Lua API: ' .. tostring(e))
            assert(RC:call_service('remote-probe', 'remote', {}).from == 'remote', 'the JSON export path still calls it')
        "#,
        )
        .await;
        host.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn remote_only_registration_holds_and_releases_a_callable_effect() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["remote-reg"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        let (caller, owner) = json_caller_as_owner(&host);
        global(&host, "RC", caller);
        exec(
            &host,
            r#"
            RELEASED = 0
            PROVIDE('remote-reg', { add = function(_, caller)
                return caller:effect(function()
                    return function() mare.task.sleep(5); RELEASED = RELEASED + 1 end
                end, 'remote registration')
            end }, { contract = { methods = {
                add = { doc = 'register', expose = 'remote', registration = true }
            } } })
            HELD = RC:call_service('remote-reg', 'add', {}).registration_id
            assert(type(HELD) == 'string')
        "#,
        )
        .await;
        let id: String = eval(&host, "return HELD").await;
        assert!(host.kernel.release_registration(owner, &id).await.unwrap());
        assert!(!host.kernel.release_registration(owner, &id).await.unwrap());
        assert_eq!(eval::<i64>(&host, "return RELEASED").await, 1);
        host.shutdown().await;
    })
    .await
}

/// The JSON export's permit for a remote-only method is its own target's, taken on entry: a method
/// that export runs, calling another service's remote-only method from Lua, is refused like any
/// Lua caller (a-contracts review should-fix 1).
#[tokio::test]
async fn a_remote_only_permit_does_not_reach_a_nested_call() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["outer-probe", "inner-probe"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        exec(
            &host,
            r#"
            local remote = function(doc) return { contract = { methods = {
                [doc] = { doc = doc, expose = 'remote', result = { type = 'object' } } } } } end
            PROVIDE('inner-probe', { inner = function() return { from = 'inner' } end }, remote('inner'))
            PROVIDE('outer-probe', { outer = function()
                local inner = C.cordis:get('inner-probe')
                local ok, e = pcall(inner.inner, inner)
                return { nested = ok and 'reached' or tostring(e and e.code or e) }
            end }, remote('outer'))
            local r = RC:call_service('outer-probe', 'outer', {})
            assert(r.nested == 'method_not_found', 'the export permit reached a nested call: ' .. tostring(r.nested))
            assert(RC:call_service('inner-probe', 'inner', {}).from == 'inner', 'its own export still reaches it')
        "#,
        )
        .await;
        host.shutdown().await;
    })
    .await
}

/// Work a peer starts indirectly acts for that peer, also in every task it starts (spawn, timer,
/// select branch), and default deny applies to internal methods not marked for peers.
#[tokio::test]
async fn a_peer_scope_follows_spawned_work_into_contract_operations() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["scope-probe"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        exec(
            &host,
            r#"
            CALLS = 0
            PROVIDE('scope-probe', {op = function() CALLS = CALLS + 1 end, internal = function() end,
                read = function() return 1 end}, {contract = {methods = {
                op = {doc = 'o', expose = 'both', access = 'primary', result = {type = 'object'}},
                internal = {doc = 'i'},
                read = {doc = 'r', access = 'peer'}}}})
            PROBE = C.cordis:get('scope-probe')
        "#,
        )
        .await;
        let deny: mare_shared::authority::Grant = std::rc::Rc::new(|_, _, access| access == "peer");
        let run = host
            .lua()
            .load(
                r#"
            local direct = pcall(PROBE.op, PROBE)
            local done, timed = mare.task.token(), mare.task.token()
            local spawned, timer
            mare.task.spawn(function() spawned = pcall(PROBE.op, PROBE); done:cancel() end)
            mare.task.sleep(10000, done)
            mare.task.spawn(function() mare.task.sleep(1); timer = pcall(PROBE.op, PROBE); timed:cancel() end)
            mare.task.sleep(10000, timed)
            local _, branch = mare.task.select(function() return pcall(PROBE.op, PROBE) end)
            local internal = pcall(PROBE.internal, PROBE)
            local read = pcall(PROBE.read, PROBE)
            return direct, spawned, timer, branch, internal, read
        "#,
            )
            .into_function()
            .unwrap();
        let (direct, spawned, timer, branch, internal, read): (bool, bool, bool, bool, bool, bool) =
            mare_shared::authority::scope(deny, run.call_async(())).await.unwrap();
        assert!(!direct && !spawned && !timer && !branch, "a primary-only operation ran for a peer");
        assert!(!internal, "default deny: an internal method not marked for peers is refused");
        assert!(read, "an internal read marked access = peer runs");
        exec(&host, "assert(CALLS == 0); PROBE:op(); assert(CALLS == 1, 'host code is not restricted')").await;
        host.shutdown().await;
    })
    .await
}

/// Provider plumbing that performs a public operation needs that operation's authorization
/// (session restoration switches the model through `select_model`, which authorizes
/// `set_model`), and the public setter and restoration share the provider's constraints.
#[tokio::test]
async fn spi_setters_need_the_public_operation_and_share_its_constraints() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &[]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        global(&host, "L", host.service_table("llm").unwrap());
        exec(&host, "P = C.cordis:get('llm')").await;
        let only_reads: mare_shared::authority::Grant =
            std::rc::Rc::new(|_, method, access| access == "peer" && method == "list_models");
        let run = host
            .lua()
            .load(
                r#"
            local spi = P --[[@as mare.LlmSpi]]
            local a, ea = pcall(spi.select_model, spi, 'faux/echo2', {save = false, checked = true})
            local b, eb = pcall(P.set_model, P, 'faux/echo2', {save = false})
            return a, b, ea.code, eb.code
        "#,
            )
            .into_function()
            .unwrap();
        let (spi_ok, public_ok, spi_code, public_code): (bool, bool, String, String) =
            mare_shared::authority::scope(only_reads, run.call_async(())).await.unwrap();
        assert!(!spi_ok && !public_ok && spi_code == "denied" && public_code == "denied");
        // one provider constraint, seen by both the public setter and restoration
        exec(
            &host,
            r#"
            local select = L.select_model
            L.select_model = function(self, ref, opts)
                if ref == 'faux/echo2' then
                    error({ code = 'llm.model_unavailable', message = 'model refused by the provider' }, 0)
                end
                return select(self, ref, opts)
            end
            local ok, err = pcall(P.set_model, P, 'faux/echo2', {save = false})
            assert(not ok and tostring(err):find('refused by the provider', 1, true), tostring(err))
            local ok2 = pcall(P.select_model, P, 'faux/echo2', {save = false, checked = true})
            assert(not ok2)
            assert(P:set_model('faux/echo', {save = false}).ref == 'faux/echo', 'the picker passes save')
            L.select_model = select
        "#,
        )
        .await;
        host.shutdown().await;
    })
    .await
}

/// Concurrent releases of one registration run its disposer once.
#[tokio::test]
async fn concurrent_releases_of_one_registration_run_its_disposer_once() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["slow-release"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        // the registration is made and released by an owner record: release_registration is the
        // kernel's per-owner release (the path RPC callers take); on the tree `C` is the transition
        // layer's table, whose registrations the contracts host plugin holds
        let (caller, caller_id) = json_caller_as_owner(&host);
        global(&host, "RC", caller);
        exec(
            &host,
            r#"
            RUNS = 0
            PROVIDE('slow-release', {reg = function() return function()
                RUNS = RUNS + 1; mare.task.sleep(50)
            end end}, {contract = {methods = {reg = {doc = 'r', expose = 'both', registration = true}}}})
            HELD = RC:call_service('slow-release', 'reg', {}).registration_id
        "#,
        )
        .await;
        let id: String = eval(&host, "return HELD").await;
        let (first, second) = tokio::join!(
            host.kernel.release_registration(caller_id, &id),
            host.kernel.release_registration(caller_id, &id)
        );
        assert_eq!([first.unwrap(), second.unwrap()].iter().filter(|released| **released).count(), 1);
        assert_eq!(eval::<i64>(&host, "return RUNS").await, 1);
        host.shutdown().await;
    })
    .await
}

/// Restoring a session for a caller without llm.set_model / llm.set_effort is refused before
/// the session is published: nothing changes, and no default fallback runs in its place.
#[tokio::test]
async fn session_restoration_needs_the_model_operations_and_changes_nothing_when_refused() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &[]);
        let target = env.write_session(
            "restore-denied.jsonl",
            &[
                msg("m1", None, "user", "TARGET"),
                json!({"type":"model", "model":"faux/echo2", "effort":"high", "at":"m1"}),
            ],
        );
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        global(&host, "L", host.service_table("llm").unwrap());
        global(&host, "TARGET", target.to_string_lossy().to_string());
        exec(&host, "BEFORE_ID, BEFORE_MODEL = S:info(nil).id, L:current().ref").await;
        // a peer granted reads, but neither llm.set_model nor llm.set_effort
        let deny: mare_shared::authority::Grant =
            std::rc::Rc::new(|_, method, access| access == "peer" && !method.starts_with("set_"));
        let run = host
            .lua()
            .load("local ok, err = pcall(S.load, S, TARGET); return ok, type(err) == 'table' and tostring(err.code) or tostring(err)")
            .into_function()
            .unwrap();
        let (ok, code): (bool, String) = mare_shared::authority::scope(deny.clone(), run.call_async(())).await.unwrap();
        assert!(!ok && code == "denied", "{code}");
        // tree navigation restores settings too: the same check, before the leaf moves
        exec(&host, "BEFORE_LEAF = S:info(nil).leaf").await;
        let navigate = host
            .lua()
            .load("local ok, err = pcall(S.set_leaf, S, nil, nil); return ok, type(err) == 'table' and tostring(err.code) or tostring(err)")
            .into_function()
            .unwrap();
        let (moved, why): (bool, String) = mare_shared::authority::scope(deny, navigate.call_async(())).await.unwrap();
        assert!(!moved && why == "denied", "{why}");
        exec(&host, "assert(S:info(nil).leaf == BEFORE_LEAF, 'the leaf moved')").await;
        exec(&host, "assert(S:info(nil).id == BEFORE_ID, 'the session was published'); assert(L:current().ref == BEFORE_MODEL)").await;
        host.shutdown().await;
    })
    .await
}

/// One validation point: the public set_model, session restoration and tree navigation all select
/// a model through llm's select_model, so a model it refuses (an unknown provider: `nope/x`) is
/// refused on all three with the same code (`llm.unknown_model`) and the current model stays.
/// (Coordinator ruling: the built-in llm is the subject; the old wrapped-replacement version went
/// with the provider stack, and the replacement admission rule is
/// a_replacement_overriding_only_the_public_setter_is_refused.)
#[tokio::test]
async fn one_validation_point_refuses_a_model_on_the_setter_restoration_and_tree_navigation() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &[]);
        let target = env.write_session(
            "unknown.jsonl",
            &[msg("m1", None, "user", "TARGET"), json!({"type":"model", "model":"nope/x", "at":"m1"})],
        );
        // a tree: the m2 branch records the refused model, the m3 branch does not
        let tree = env.write_session(
            "tree.jsonl",
            &[
                msg("m1", None, "user", "ROOT"),
                msg("m2", Some("m1"), "user", "TWO"),
                json!({"type":"model", "model":"nope/x", "at":"m2"}),
                msg("m3", Some("m1"), "user", "THREE"),
            ],
        );
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        global(&host, "TARGET", target.to_string_lossy().to_string());
        global(&host, "TREE", tree.to_string_lossy().to_string());
        exec(
            &host,
            r#"
            -- restoration and navigation report a refused model as a warning (store.lua warn)
            NOTES = {}
            mare.ui.connected = function() return true end
            mare.ui.notify = function(t) NOTES[#NOTES + 1] = tostring(t) end
            local function refused_notes()
                local n = 0
                for _, t in ipairs(NOTES) do
                    if t:find('session model not restored: llm.unknown_model', 1, true) then n = n + 1 end
                end
                return n
            end
            local P = C.cordis:get('llm')
            assert(P:set_model('faux/echo', { save = false }).ref == 'faux/echo')
            -- the public setter
            local ok, err = pcall(P.set_model, P, 'nope/x', { save = false })
            assert(not ok and type(err) == 'table' and err.code == 'llm.unknown_model', tostring(err))
            assert(P:current().ref == 'faux/echo', 'the setter changed the model')
            -- session restoration
            assert(S:load(TARGET))
            assert(refused_notes() == 1, 'restoration did not refuse through select_model: ' .. table.concat(NOTES, ' ; '))
            assert(P:current().ref == 'faux/echo', 'restoration went around the check')
            -- tree navigation: the leaf moves, the refused model does not come with it
            assert(S:load(TREE))
            local ok3, err3 = pcall(S.set_leaf, S, 'm2')
            assert(ok3, 'set_leaf failed: ' .. tostring(err3))
            assert(refused_notes() == 2, 'tree navigation did not refuse through select_model: ' .. table.concat(NOTES, ' ; '))
            assert(P:current().ref == 'faux/echo', 'tree navigation went around the check')
            assert(S:leaf(nil) == 'm2', 'the leaf did not reach the target branch: ' .. tostring(S:leaf(nil)))
        "#,
        )
        .await;
        host.shutdown().await;
    })
    .await
}

/// For work done for a peer, a method a full contract does not declare is refused, and the
/// refusal happens before the provider is read (its `__index` runs no code).
#[tokio::test]
async fn a_peer_cannot_reach_undeclared_methods_and_is_refused_before_the_provider_runs() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["undeclared-probe"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        exec(&host, r#"
            PROVIDE('undeclared-probe', {get = function() return {} end},
                {contract = {methods = {get = {doc = 'g', expose = 'both', access = 'peer', result = {type = 'object'}}}}})
            PROBE = C.cordis:get('undeclared-probe')
            LLM = C.cordis:get('llm')
        "#).await;
        let peer: mare_shared::authority::Grant = std::rc::Rc::new(|_, _, access| access == "peer");
        let run = host.lua().load(r#"
            local sok, secret = pcall(function() return PROBE.secret end)
            -- a key that is not a string is never a declared method: refused, not "no contract"
            local nok, numeric = pcall(function() return PROBE[1] end)
            local bok, boolean = pcall(function() return PROBE[true] end)
            assert(not (nok and numeric ~= nil) and not (bok and boolean ~= nil), 'a non-string key reached the provider for a peer')
            local called = pcall(function() return PROBE:secret() end)
            assert(not called, 'an undeclared method was callable for a peer')
            local get = PROBE.get
            local ok = pcall(get, PROBE)
            local login = pcall(function() return LLM:login_api_key('openai', 'API key', { key = 'sk-x' }) end)
            return sok and secret ~= nil, ok, login
        "#).into_function().unwrap();
        let (secret, ok, login): (bool, bool, bool) =
            mare_shared::authority::scope(peer, run.call_async(())).await.unwrap();
        assert!(!secret, "an undeclared method was reachable for a peer");
        assert!(ok, "a declared, granted method still works");
        assert!(!login, "llm.login_api_key is not in the contract: refused for a peer");
        // the contract is the whole surface: host code is refused an undeclared method too
        // (REV-BASE p1), and still reaches a declared one
        exec(
            &host,
            r#"local ok, v = pcall(function() return PROBE.secret end)
               assert(ok and v == nil, 'an undeclared key reads as nil')
               assert(not pcall(function() return PROBE:secret() end), 'an undeclared method was callable from host code')
               assert(not pcall(RC.call_service, RC, 'undeclared-probe', 'secret', {}), 'an undeclared method was callable as JSON')"#,
        )
        .await;
        host.shutdown().await;
    })
    .await
}

/// A provider's stream error raised inside mare_lib.with_response (how providers read a
/// response) keeps its own `code` and `kind`: context_length_exceeded stays a context overflow
/// (compaction runs), it does not become `internal` or `fatal`.
#[tokio::test]
async fn llm_stream_keeps_a_providers_native_error_code_and_kind() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &[]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        let kind: String = eval(
            &host,
            r#"
            local llm = C.cordis:get('llm')
            llm:register_provider({ name = 'native-code', models = { { id = 'm', name = 'M' } },
                is_configured = function() return true end,
                stream = function()
                    return require('mare_lib').with_response(llm, {}, function()
                        error({ code = 'context_length_exceeded', kind = 'context_overflow', status = 400,
                            message = 'prompt is too long' }, 0)
                    end)
                end })
            local m = llm:stream({ model = { ref = 'native-code/m', provider = 'native-code', id = 'm' }, messages = {} },
                function() end)
            return tostring(m.error_kind)
            "#,
        )
        .await;
        assert_eq!(kind, "context_overflow");
        host.shutdown().await;
    })
    .await
}

/// An empty Lua table is an array where the contract's schema says array, an object where it
/// says object (a marked empty array included), and stays as before where it says nothing, for
/// results and arguments alike, Lua and JSON callers alike. Scenario after Neovim, whose typed
/// conversion takes `{}` where a Dict is expected (test/functional/lua/ui_event_spec.lua:329
/// `nvim_set_hl(0, 'Pmenu', {})`, buffer_updates_spec.lua:1065; src/nvim/lua/converter.c:886-889).
#[tokio::test]
async fn empty_tables_take_the_shape_the_contract_declares() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["shape", "variant"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        exec(
            &host,
            r#"
            local list = { type = 'object', properties = { data = { type = 'array', items = { type = 'string' } },
                meta = { type = 'object', additionalProperties = { type = 'string' } }, any = {} },
                required = { 'data', 'meta' }, additionalProperties = false }
            local pair = { type = 'object', properties = {
                a = { type = 'object', properties = { item = { type = 'array' } }, required = { 'item' } },
                b = { type = 'object', properties = { item = { type = 'object' } }, required = { 'item' } } },
                required = { 'a', 'b' }, additionalProperties = false }
            REMOVE = PROVIDE('shape', {
                list = function() return { data = {}, meta = mare.json.array(), any = {} } end,
                -- one empty table in two positions that need different shapes
                shared = function() local x = {} return { data = x, meta = x } end,
                -- a shared non-empty parent whose empty field needs a different shape in each place
                nested = function() local p = { item = {} } return { a = p, b = p } end,
                alias_in = function(_, _, a, opts)
                    RECEIVED = mare.json.encode({ a = a, b = opts.b })
                    return 'ok'
                end,
                nested_in = function(_, _, a, opts)
                    RECEIVED = mare.json.encode({ a = a, b = opts.b })
                    return 'ok'
                end,
                -- the provider records what it received, before any result shaping
                tags = function(_, _, tags, opts)
                    RECEIVED = mare.json.encode({ tags = tags, labels = opts.labels })
                    return { data = {}, meta = {} }
                end,
            }, { contract = { methods = {
                list = { doc = 'l', expose = 'both', result = list },
                shared = { doc = 's', expose = 'both', result = list },
                nested = { doc = 'n', expose = 'both', result = pair },
                alias_in = { doc = 'a', expose = 'both', order = { 'a', '...' }, result = { type = 'string' },
                    params = { type = 'object', properties = {
                        a = { type = 'object', properties = { b = { type = 'array' } }, required = { 'b' } },
                        b = { type = 'object' } }, required = { 'a', 'b' }, additionalProperties = false } },
                nested_in = { doc = 'n', expose = 'both', order = { 'a', '...' }, result = { type = 'string' },
                    params = { type = 'object', properties = { a = pair.properties.a, b = pair.properties.b },
                        required = { 'a', 'b' }, additionalProperties = false } },
                tags = { doc = 't', expose = 'both', order = { 'tags', '...' }, result = list,
                    params = { type = 'object', properties = { tags = { type = 'array', items = { type = 'string' } },
                        labels = { type = 'object', additionalProperties = { type = 'string' } } },
                        required = { 'tags', 'labels' }, additionalProperties = false } },
            } } })
            P = C.cordis:get('shape')
            "#,
        )
        .await;
        // a Lua caller: results and arguments validate with plain empty tables
        // what the proxy delivers is shaped too: the caller's result and the provider's arguments
        let delivered: String = eval(&host, "return mare.json.encode(P:list())").await;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&delivered).unwrap(),
            json!({ "data": [], "meta": {}, "any": {} })
        );
        let passed: String = eval(&host, "P:tags({}, { labels = mare.json.array() }); return RECEIVED").await;
        assert_eq!(serde_json::from_str::<serde_json::Value>(&passed).unwrap(), json!({ "tags": [], "labels": {} }));
        // a shared empty table gets a correct shape in each position, results and arguments alike
        let shared: String = eval(&host, "return mare.json.encode(P:shared())").await;
        assert_eq!(serde_json::from_str::<serde_json::Value>(&shared).unwrap(), json!({ "data": [], "meta": {} }));
        let aliased: String = eval(&host, "local x = {} P:tags(x, { labels = x }); return RECEIVED").await;
        assert_eq!(serde_json::from_str::<serde_json::Value>(&aliased).unwrap(), json!({ "tags": [], "labels": {} }));
        // a shared non-empty parent: each place gets its own shape (terra b19a)
        let nested: String = eval(&host, "return mare.json.encode(P:nested())").await;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&nested).unwrap(),
            json!({ "a": { "item": [] }, "b": { "item": {} } })
        );
        let nested_in: String = eval(&host, "local p = { item = {} } P:nested_in(p, { b = p }); return RECEIVED").await;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&nested_in).unwrap(),
            json!({ "a": { "item": [] }, "b": { "item": {} } })
        );
        // the positional argument and the opts table are one table needing different shapes:
        // nothing can be delivered right, so the call is refused before the provider runs (b27a)
        let same: String = eval(
            &host,
            "RECEIVED = nil local p = { b = {} } \
             local ok = pcall(P.alias_in, P, p, p) return tostring(ok) .. '|' .. tostring(RECEIVED)",
        )
        .await;
        assert_eq!(same, "false|nil");
        // a refused call leaves the caller's tables as they were (lazy#44 #7: the positional
        // argument's empty table had been marked as an array before the conflict was found)
        let untouched: String = eval(
            &host,
            "local p = { b = {} } local before = mare.json.encode(p) pcall(P.alias_in, P, p, p) \
             return before .. '|' .. mare.json.encode(p)",
        )
        .await;
        assert_eq!(untouched, r#"{"b":{}}|{"b":{}}"#);
        // a JSON caller: arrays where the schema says array, objects where it says object; the
        // untyped field keeps the old encoding (an empty table is an object)
        let listed: String = eval(&host, "return mare.json.encode(RC:call_service('shape', 'list', {}))").await;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&listed).unwrap(),
            json!({ "data": [], "meta": {}, "any": {} })
        );
        let tagged: String =
            eval(&host, "return mare.json.encode(RC:call_service('shape', 'tags', { tags = {}, labels = {} }))").await;
        assert_eq!(serde_json::from_str::<serde_json::Value>(&tagged).unwrap()["data"], json!([]));
        exec(&host, "assert(REMOVE())").await;
        // oneOf with two object branches told apart by `kind` (const): the value's own fields pick
        // the branch, so x = {} is an array for kind a and an object for kind b
        exec(
            &host,
            r#"
            local variant = { oneOf = {
                { type = 'object', properties = { kind = { const = 'a' }, x = { type = 'array' } },
                    required = { 'kind', 'x' }, additionalProperties = false },
                { type = 'object', properties = { kind = { const = 'b' }, x = { type = 'object' } },
                    required = { 'kind', 'x' }, additionalProperties = false },
            } }
            REMOVE = PROVIDE('variant', {
                get = function(_, _, kind) return { kind = kind, x = {} } end,
            }, { contract = { methods = {
                get = { doc = 'g', expose = 'both', order = { 'kind' }, result = variant,
                    params = { type = 'object', properties = { kind = { type = 'string' } }, required = { 'kind' },
                        additionalProperties = false } },
            } } })
            V = C.cordis:get('variant')
            "#,
        )
        .await;
        exec(&host, "assert(V:get('a').kind == 'a' and V:get('b').kind == 'b')").await;
        for (kind, x) in [("a", json!([])), ("b", json!({}))] {
            let encoded: String = eval(
                &host,
                &format!("return mare.json.encode(RC:call_service('variant', 'get', {{ kind = '{kind}' }}))"),
            )
            .await;
            assert_eq!(serde_json::from_str::<serde_json::Value>(&encoded).unwrap(), json!({ "kind": kind, "x": x }));
        }
        exec(&host, "assert(REMOVE())").await;
        host.shutdown().await;
    })
    .await
}

/// llm.providers is a peer-readable operation: it gives each provider as data, never the
/// provider's own functions (stream, login, credentials), which work done for a peer must not
/// reach (API2c 2).
#[tokio::test]
async fn llm_providers_are_data_without_the_providers_functions() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &[]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        let functions: i64 = eval(
            &host,
            r#"local n = 0
               for _, p in ipairs(C.cordis:get('llm'):providers()) do
                 for _, v in pairs(p) do if type(v) == 'function' then n = n + 1 end end
               end
               return n"#,
        )
        .await;
        assert_eq!(functions, 0);
        let faux: String =
            eval(&host, "for _, p in ipairs(C.cordis:get('llm'):providers()) do if p.name == 'faux' then return tostring(p.configured) end end").await;
        assert_eq!(faux, "true");
        host.shutdown().await;
    })
    .await
}

/// A call bound to the session holds it across a session provider's replacement: a reload gives
/// a new provider instance, and that instance must not switch sessions while the hold lasts
/// (API2c 5; terra api2 r4 #6: holds were the old instance's private state).
#[tokio::test]
async fn a_session_hold_outlives_the_session_providers_replacement() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &[]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        exec(&host, "local S = C.cordis:get('session') RELEASE = S.hold and C.cordis:get('session').hold(C.cordis:get('session'), C)").await;
        host.reload_all().await.unwrap();
        let switched: String = eval(
            &host,
            "local ok, e = pcall(function() return C.cordis:get('session'):new() end) return tostring(ok) .. '|' .. tostring(type(e) == 'table' and e.code or e)",
        )
        .await;
        assert!(switched.starts_with("false|busy"), "{switched}");
        exec(&host, "RELEASE()").await;
        let after: bool = eval(&host, "return (pcall(function() return C.cordis:get('session'):new() end))").await;
        assert!(after, "the switch goes through once the hold is released");
        host.shutdown().await;
    })
    .await
}

/// Releasing an owner's registrations can be cancelled midway (a shutdown deadline): every
/// handle stays queued until released, so a later retry still releases it (API2c 6; terra api2
/// r4 #8: handles taken out of the queue were dropped with the cancelled future).
#[tokio::test]
async fn a_cancelled_release_keeps_its_handles_for_the_retry() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["slow-release"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        let (owner, owner_id) = json_caller_as_owner(&host);
        global(&host, "OWNER", owner);
        exec(
            &host,
            r#"RELEASED = 0
               PROVIDE('slow-release', { reg = function()
                   return function() mare.task.sleep(200) RELEASED = RELEASED + 1 end
               end }, { contract = { methods = { reg = { doc = 'r', expose = 'both', registration = true } } } })
               OWNER:call_service('slow-release', 'reg', {})
               OWNER:call_service('slow-release', 'reg', {})"#,
        )
        .await;
        let cancelled =
            tokio::time::timeout(std::time::Duration::from_millis(50), host.kernel.dispose_ctx(owner_id)).await;
        assert!(cancelled.is_err(), "the release was cancelled midway");
        assert_eq!(host.kernel.retry_releases().await, 0, "nothing left pending after the retry");
        assert_eq!(eval::<i64>(&host, "return RELEASED").await, 2, "both registrations were released");
        host.shutdown().await;
    })
    .await
}

/// Every model selection goes through select_model (its contract: authorizes = set_model), so a
/// replacement provider that overrides set_model but not select_model would leave restoration
/// and tree navigation unconstrained: such a provider is refused at registration (API2c 8).
#[tokio::test]
async fn a_replacement_overriding_only_the_public_setter_is_refused() {
    // The admission rule llm's set_model / select_model rely on (`authorizes`: select_model performs
    // set_model, and restoration and tree navigation go through it): a provider defining the public
    // method without any method that performs it is refused. On the cordis tree's single slot there
    // is no running llm to wrap, so the rule is checked on a service whose contract declares the
    // same pair (dispatch/services.rs `authorizes`).
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["setter-probe"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        let refused: String = eval(
            &host,
            r#"local contract = { contract = { methods = {
                   set_mode = { doc = 'public setter', expose = 'both', params = { type = 'object', properties = {}, additionalProperties = false }, order = {}, result = { type = 'object' } },
                   select_mode = { doc = 'performs set_mode', authorizes = 'set_mode' },
               } } }
               -- like a replacement wrapping a running provider: select_mode is inherited from a parent class,
               -- only the public setter is the replacement's own
               local Base = require('cordis').class('SetterBase', mare.Service)
               function Base:select_mode() return {} end
               function Base:set_mode() return {} end
               local ok, e = pcall(PROVIDE, 'setter-probe', { set_mode = function() return {} end }, contract, Base)
               return ok and 'accepted' or tostring(e)"#,
        )
        .await;
        assert!(refused.contains("overrides `set_mode` without `select_mode`"), "{refused}");
        host.shutdown().await;
    })
    .await
}

// an_empty_full_contract_is_not_replaced_by_an_empty_name_only_one went with the provider stack:
// a second provide while the name is held is refused with already_provided on the single slot
// (ck2_semantics::a_taken_slot_refuses_a_second_provide_and_nothing_falls_back), and after a
// withdrawal any contract may be declared again.
/// The `authorizes` rule by class layer (CK-3 kernel contracts): the class that defines the public
/// method must define a performer too, or a more derived one must. Refused: the public setter
/// overridden with no performer anywhere. Admitted: both overridden in the subclass; both inherited
/// together from the parent.
#[tokio::test]
async fn the_authorizes_rule_follows_the_class_that_overrides_the_setter() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["setter-none", "setter-both", "setter-inherited"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        let (none, both, inherited): (String, String, String) = eval(
            &host,
            r#"local contract = { contract = { methods = {
                   set_mode = { doc = 'public setter', expose = 'both', params = { type = 'object', properties = {}, additionalProperties = false }, order = {}, result = { type = 'object' } },
                   select_mode = { doc = 'performs set_mode', authorizes = 'set_mode', optional = true },
               } } }
               local function try(name, impl, parent)
                 local ok, e = pcall(PROVIDE, name, impl, contract, parent)
                 return ok and 'accepted' or tostring(e)
               end
               local Bare = require('cordis').class('SetterBare', mare.Service)
               function Bare:set_mode() return {} end
               local Full = require('cordis').class('SetterFull', mare.Service)
               function Full:set_mode() return {} end
               function Full:select_mode() return {} end
               return try('setter-none', { set_mode = function() return {} end }, Bare),
                 try('setter-both', { set_mode = function() return {} end, select_mode = function() return {} end }, Full),
                 try('setter-inherited', {}, Full)"#,
        )
        .await;
        host.shutdown().await;
        assert!(none.contains("overrides `set_mode` without `select_mode`"), "no performer anywhere: {none}");
        assert_eq!(both, "accepted", "both overridden in the subclass");
        assert_eq!(inherited, "accepted", "both inherited from the parent");
    })
    .await
}

/// Admission walks a provider's class chain to mare.Service; a chain deeper than its limit is
/// refused, never admitted unchecked (a-contracts review should-fix 3).
#[tokio::test]
async fn a_class_chain_deeper_than_the_limit_is_refused() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["deep-probe"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        let refused: String = eval(
            &host,
            r#"local parent = mare.Service
               for i = 1, 20 do parent = require('cordis').class('Deep' .. i, parent) end
               local ok, e = pcall(PROVIDE, 'deep-probe', { f = function() return {} end },
                 { contract = { methods = { f = { doc = 'f', expose = 'both', result = { type = 'object' } } } } }, parent)
               return ok and 'accepted' or tostring(e)"#,
        )
        .await;
        host.shutdown().await;
        assert!(refused.contains("deeper than"), "{refused}");
    })
    .await
}

/// A class chain that comes back to a table it already passed is refused, not admitted with the
/// layers seen before the repeat checked (review a-contracts-q 3).
#[tokio::test]
async fn a_class_chain_that_repeats_a_table_is_refused() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["loop-probe"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        let refused: String = eval(
            &host,
            r#"local cordis = require('cordis')
               local A = cordis.class('LoopA', mare.Service)
               function A:constructor(c, ...) mare.Service.constructor(self, c, ...) end
               local B = cordis.class('LoopB', A)
               rawset(A, 'super', B)
               local ok, e = pcall(PROVIDE, 'loop-probe', { f = function() return {} end },
                 { contract = { methods = { f = { doc = 'f', expose = 'both', result = { type = 'object' } } } } }, B)
               return ok and 'accepted' or tostring(e)"#,
        )
        .await;
        host.shutdown().await;
        assert!(refused.contains("repeats a table"), "{refused}");
    })
    .await
}

/// A provider whose method is inherited from a parent class is one provider: the methods Lua
/// callers can reach are the methods JSON callers see listed and can call (one way of reading it).
#[tokio::test]
async fn inherited_class_methods_are_exposed_the_same_to_lua_and_json() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["meta-probe"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        exec(
            &host,
            r#"
            local Base = require('cordis').class('MetaBase', mare.Service)
            function Base:extra() return {from = 'extra'} end
            REMOVE = PROVIDE('meta-probe', {get = function() return {from = 'base'} end}, {contract = {methods = {
                get = {doc = 'g', expose = 'both', result = {type = 'object'}},
                extra = {doc = 'e', expose = 'both', optional = true, result = {type = 'object'}},
                absent = {doc = 'a', expose = 'both', optional = true, result = {type = 'object'}},
            }}}, Base)
            assert(C.cordis:get('meta-probe'):extra().from == 'extra')
            assert(RC:call_service('meta-probe', 'extra', {}).from == 'extra', 'an inherited method is callable as JSON')
            assert(not pcall(RC.call_service, RC, 'meta-probe', 'absent', {}), 'an unimplemented optional method is not')
        "#,
        )
        .await;
        let listed = host.kernel.service_exports();
        let methods =
            listed.iter().find(|s| s["name"] == "meta-probe").unwrap()["methods"].as_object().unwrap().clone();
        assert!(
            methods.contains_key("extra") && methods.contains_key("get") && !methods.contains_key("absent"),
            "{methods:?}"
        );
        exec(&host, "assert(REMOVE())").await;
        host.shutdown().await;
    })
    .await
}

/// Whether a provider has an optional method is read once, at registration, and both Lua and
/// JSON callers go by that: a method added to the implementation afterwards is absent for both,
/// one present at registration is there for both (API2c 7; terra api2 r4).
#[tokio::test]
async fn optional_methods_exist_for_lua_and_json_alike() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["opt-svc", "opt-svc2"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        json_caller(&host);
        let seen: String = eval(
            &host,
            r#"local impl = { base = function() return "b" end }
               local spec = { doc = 'x', expose = 'both', result = { type = 'string' } }
               PROVIDE('opt-svc', impl, { contract = { methods = { base = spec,
                   extra = { doc = 'x', expose = 'both', result = { type = 'string' }, optional = true } } } })
               impl.extra = function() return "late" end
               local json = pcall(RC.call_service, RC, 'opt-svc', 'extra', {})
               local p = C.cordis:get('opt-svc')
               return tostring(json) .. '|' .. tostring(p.extra)"#,
        )
        .await;
        assert_eq!(seen, "false|nil");
        // the other direction: a method present at registration is there for every caller
        let present: String = eval(
            &host,
            r#"local impl = { base = function() return "b" end, extra = function() return "e" end }
               local spec = { doc = 'x', expose = 'both', result = { type = 'string' } }
               PROVIDE('opt-svc2', impl, { contract = { methods = { base = spec,
                   extra = { doc = 'x', expose = 'both', result = { type = 'string' }, optional = true } } } })
               impl.extra = nil
               local p = C.cordis:get('opt-svc2')
               return type(p.extra) .. '|' .. tostring(RC:call_service('opt-svc2', 'extra', {}))"#,
        )
        .await;
        assert_eq!(present, "function|e");
        host.shutdown().await;
    })
    .await
}

/// A registration's reference belongs to it: once withdrawn it stays refused, even when the same
/// implementation is provided again (terra api2 r4 #4).
#[tokio::test]
async fn a_withdrawn_registrations_reference_stays_refused_when_the_impl_is_provided_again() {
    local(async {
        let env = TestEnv::new().await;
        svc_plugins(&env, &["view-c"]);
        let host = env.host().user_plugins().faux(json!([])).build().await;
        expose(&host);
        svc(&host).await;
        let revived: String = eval(
            &host,
            r#"local impl = { f = function() return "f" end }
               local base = { doc = 'x', expose = 'both', result = { type = 'string' } }
               local remove = PROVIDE('view-c', impl, { contract = { methods = { f = base } } })
               local old = C.cordis:get('view-c')
               assert(old:f() == "f")
               remove()
               PROVIDE('view-c', impl, { contract = { methods = { f = base } } })
               local ok = pcall(old.f, old)
               return tostring(ok) .. '|' .. tostring(C.cordis:get('view-c'):f())"#,
        )
        .await;
        assert_eq!(revived, "false|f");
        host.shutdown().await;
    })
    .await
}

/// A plugin written against the public contracts checks a service's methods the way they were
/// always documented: `type(ctx.agent.activity) == "function"` (mare-plugins session-search). A
/// built-in published as a mare.Service (CK-3) keeps that, read through a native ctx (cordis-lua D2: a traced method that is a Lua function reads as one),
/// and calling the methods works.
#[tokio::test]
async fn a_plugin_checking_public_service_methods_sees_functions() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.home.path().join("config/plugins");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("native-contract-probe.lua"),
            r#"return { name = "native-contract-probe", inject = { "agent", "output", "session", "llm" },
              apply = function(ctx)
                assert(type(ctx.agent.activity) == "function", "agent.activity is not a function")
                assert(type(ctx.output.save) == "function", "output.save is not a function")
                assert(type(ctx.session.info) == "function", "session.info is not a function")
                assert(type(ctx.llm.current) == "function", "llm.current is not a function")
                assert(rawequal(ctx.agent.activity, ctx.agent.activity), "a method read twice is not the same")
                assert(type(ctx.agent:activity()) == "table", "agent:activity() did not answer")
                assert(type(ctx.session:info().id) == "string", "session:info() did not answer")
                mare.g.native_contract_probe = true
              end }"#,
        )
        .unwrap();
        let h = env.host().faux(json!([])).user_plugins().build().await;
        let problems = h.kernel.problems();
        let native: bool = eval(&h, "return mare.g.native_contract_probe == true").await;
        h.shutdown().await;
        assert!(native, "the native plugin did not start: {problems:?}");
    })
    .await
}
