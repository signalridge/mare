//! The public JSON surface uses the existing provider stack and caller-owned lifetimes.
use crate::common::*;
use serde_json::json;

#[tokio::test]
async fn service_exports_validate_arguments_results_and_exact_registration_disposal() {
    local(async {
        let env=TestEnv::new().await;
        let host=env.host().faux(json!([])).build().await;
        expose(&host);
        exec(&host,r#"
            CALLS=0
            local function echo_contract()
                return {methods={echo={doc='echo',expose='both',
                    params={type='object',properties={text={type='string'}},required={'text'},additionalProperties=false},
                    order={'text'},result={type='string'}}}}
            end
            local function provide(value)
                return C:provide('export-probe',{echo=function(_,caller,text)
                    assert(caller==C);CALLS=CALLS+1;return value..text
                end},{contract=echo_contract()})
            end
            REMOVE_OLD=provide('old:')
            assert(C:call_service('export-probe','echo',{text='one'})=='old:one')
            assert(not pcall(C.call_service,C,'export-probe','echo',{text=42}))
            assert(not pcall(C.call_service,C,'export-probe','echo',{text='one',unknown=true}))
            assert(not pcall(C.call_service,C,'export-probe','_hidden',{}))
            local cancelled=mare.task.token();cancelled:cancel()
            assert(not pcall(C.call_service,C,'export-probe','echo',{text='cancelled'},{cancel=cancelled}))
            assert(CALLS==1,'invalid or cancelled input reached the handler')
            assert(REMOVE_OLD() and not REMOVE_OLD())
            REMOVE_NEW=provide('new:')
            assert(not REMOVE_OLD() and C:call_service('export-probe','echo',{text='two'})=='new:two')
            assert(not pcall(C.provide,C,'bad-export',{echo=function()end},{contract={methods={
                echo={doc='bad',expose='both',params={type='object',unknownKeyword=true},result={}}}}}))
            assert(C:inject('bad-export')==nil,'failed declaration published a provider')
            -- every parameter maps to one Lua argument; an unmapped one is refused at declaration
            assert(not pcall(C.provide,C,'unmapped',{f=function()end},{contract={methods={f={doc='f',expose='both',
                params={type='object',properties={a={type='string'}},additionalProperties=false},result={}}}}}))
            -- lua-only methods are not reachable as JSON
            local lua_only=C:provide('lua-only',{f=function()return 1 end},{contract={methods={f={doc='f'}}}})
            assert(not pcall(C.call_service,C,'lua-only','f',{}))
            assert(lua_only())
            local remove=C:provide('bad-result',{get=function()return 'wrong' end},{contract={methods={
                get={doc='get',expose='both',result={type='integer'}}}}})
            assert(not pcall(C.call_service,C,'bad-result','get',{}))
            -- trailing opts, nil+message as an error, nothing as {}, registrations as ids
            local released=false
            local remove_shape=C:provide('shape-probe',{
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
            local o=C:call_service('shape-probe','opts',{a='x',b='y'})
            assert(o.a=='x' and o.b=='y')
            assert(C:call_service('shape-probe','opts',{a='x'}).b=='none')
            local ok,err=pcall(C.call_service,C,'shape-probe','fail',{})
            assert(not ok and tostring(err):find('expected failure',1,true),tostring(err))
            assert(next(C:call_service('shape-probe','void',{}))==nil)
            local reg=C:call_service('shape-probe','reg',{})
            assert(type(reg.registration_id)=='string' and not released)
            assert(remove_shape())
            assert(remove() and REMOVE_NEW())
        "#).await;
        host.shutdown().await;
    }).await
}

#[tokio::test]
async fn withdrawing_a_service_closes_in_flight_calls_then_falls_back() {
    local(async {
        let env=TestEnv::new().await;let host=env.host().faux(json!([])).build().await;expose(&host);
        exec(&host,r#"
            local options={contract={methods={get={doc='get',expose='both',result={type='integer'}}}}}
            BASE=C:provide('withdraw-probe',{get=function()return 1 end},options)
            CLOSED=0;STARTED=false
            REMOVE=C:provide('withdraw-probe',{get=function()
                local guard <close> = setmetatable({},{__close=function()
                    assert(mare.exec.current().call_id=='cancel-context','close lost its caller context')
                    CLOSED=CLOSED+1
                end})
                STARTED=true;mare.task.sleep(10000);return 2
            end},options)
        "#).await;
        let function=host.lua().load("return mare.exec.run({tool='service-close',call_id='cancel-context'},function()return C:call_service('withdraw-probe','get',{})end)").into_function().unwrap();
        let call=function.call_async::<mlua::Value>(());tokio::pin!(call);
        tokio::time::timeout(std::time::Duration::from_secs(5),async {
            tokio::select! {
                result=&mut call=>panic!("service call completed before withdrawal: {result:?}"),
                _=async {while !eval::<bool>(&host,"return STARTED").await {tokio::task::yield_now().await;}}=>{}
            }
        }).await.unwrap();
        exec(&host,"assert(REMOVE())").await;
        assert!(call.await.is_err());
        exec(&host,"assert(CLOSED==1 and C:call_service('withdraw-probe','get',{})==1);assert(BASE())").await;
        host.shutdown().await;
    }).await
}

#[tokio::test]
async fn exported_handlers_keep_the_callers_execution_context() {
    local(async {
        let env = TestEnv::new().await;
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        exec(
            &host,
            r#"
            local remove=C:provide('context-probe',{get=function()
                local current=mare.exec.current();return current and current.call_id or 'missing'
            end},{contract={methods={get={doc='get',expose='both',result={type='string'}}}}})
            local result=mare.exec.run({tool='context-test',call_id='bound-call'},function()
                return C:call_service('context-probe','get',{})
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
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        let owner = mare_kernel::root_ctx(&host.kernel).unwrap();
        let owner_id = owner.borrow::<mare_kernel::Ctx>().unwrap().id;
        global(&host, "OWNER", owner);
        exec(
            &host,
            r#"
            RELEASED, FAIL_ONCE = 0, true
            REMOVE = C:provide('guard-probe', {
                pick = function(_, _, name, opts) return {name = name, save = opts and opts.save or false} end,
                none = function() return nil end,
                remote = function() return {} end,
                reg = function() return function()
                    if FAIL_ONCE then FAIL_ONCE = false; error('release failed once') end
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
            local probe = C:inject('guard-probe')
            assert(probe:pick('dark', {save = true}).save == true)
            -- the Lua proxy validates like RPC: wrong option types never reach the provider
            assert(not pcall(probe.pick, probe, 'dark', {save = 'yes'}))
            assert(not pcall(probe.pick, probe, 12))
            assert(not pcall(probe.pick, probe, 'dark', {name = 'other'}), 'opts may not override a positional')
            -- explicit nil is an error on both paths, not {}
            assert(not pcall(probe.none, probe))
            assert(not pcall(C.call_service, C, 'guard-probe', 'none', {}))
            assert(not pcall(probe.remote, probe), 'remote-only methods are not Lua API')
            -- a JSON caller's registration is held by the kernel for its owner
            HELD = OWNER:call_service('guard-probe', 'reg', {}).registration_id
        "#,
        )
        .await;
        host.kernel.dispose_ctx(owner_id).await;
        assert!(!eval::<bool>(&host, "return FAIL_ONCE").await, "disposing the owner did not call its disposer");
        // a held registration survives a failed release and can be released again
        let caller: mlua::AnyUserData = host.lua().globals().get("C").unwrap();
        let id: String = eval(&host, "return HELD").await;
        assert!(!host.kernel.release_registration(&caller, &id).await.unwrap(), "foreign id is not released");
        exec(&host, "FAIL_ONCE = true; HELD2 = C:call_service('guard-probe', 'reg', {}).registration_id").await;
        let held: String = eval(&host, "return HELD2").await;
        assert!(host.kernel.release_registration(&caller, &held).await.is_err(), "the disposer failed");
        assert!(host.kernel.release_registration(&caller, &held).await.unwrap(), "the handle stayed for a retry");
        assert!(!host.kernel.release_registration(&caller, &held).await.unwrap(), "released once");
        assert_eq!(eval::<i64>(&host, "return RELEASED").await, 1);
        exec(&host, "assert(REMOVE())").await;
        host.shutdown().await;
    })
    .await
}

/// Work a peer starts indirectly acts for that peer, also in tasks it spawns (`/logout`).
#[tokio::test]
async fn a_peer_scope_follows_spawned_work_into_contract_operations() {
    local(async {
        let env = TestEnv::new().await;
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        exec(
            &host,
            r#"
            CALLS = 0
            C:provide('scope-probe', {op = function() CALLS = CALLS + 1 end}, {contract = {methods = {
                op = {doc = 'o', expose = 'both', access = 'primary', result = {type = 'object'}}}}})
            PROBE = C:inject('scope-probe')
        "#,
        )
        .await;
        let deny: mare_shared::authority::Grant = std::rc::Rc::new(|_, _, access| access == "peer");
        let run = host
            .lua()
            .load(
                r#"
            local direct = pcall(PROBE.op, PROBE)
            local done = mare.task.token()
            local spawned
            C:spawn(function() spawned = pcall(PROBE.op, PROBE); done:cancel() end)
            mare.task.sleep(10000, done)
            return direct, spawned
        "#,
            )
            .into_function()
            .unwrap();
        let (direct, spawned): (bool, bool) = mare_shared::authority::scope(deny, run.call_async(())).await.unwrap();
        assert!(!direct && !spawned, "a primary-only operation ran for a peer");
        exec(&host, "assert(CALLS == 0); PROBE:op(); assert(CALLS == 1, 'host code is not restricted')").await;
        host.shutdown().await;
    })
    .await
}

/// A method reference kept across a provider replacement runs under the new provider's
/// contract; `ctx:service` gives non-owners a guarded view, not the implementation.
#[tokio::test]
async fn kept_references_and_service_views_follow_the_current_contract() {
    local(async {
        let env = TestEnv::new().await;
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        global(&host, "OTHER", mare_kernel::root_ctx(&host.kernel).unwrap());
        exec(&host, r#"
            local function provide(schema)
                return C:provide('swap-probe', {f = function(_, _, v) return {v = v} end, g = function() return {} end}, {contract = {methods = {
                    f = {doc = 'f', expose = 'both', order = {'v'}, result = {type = 'object'},
                        params = {type = 'object', properties = {v = schema}, additionalProperties = false}},
                    g = {doc = 'g', expose = 'both', access = 'primary', result = {type = 'object'}},
                }}})
            end
            local remove = provide({type = 'string'})
            local f = C:inject('swap-probe').f
            assert(f(nil, 'text').v == 'text')
            assert(remove())
            remove = provide({type = 'integer'})
            -- the kept reference now meets the new contract: the old argument type is refused
            local ok, err = pcall(f, nil, 'text')
            assert(not ok and type(err) == 'table' and err.code == 'invalid_arguments', tostring(err))
            assert(f(nil, 7).v == 7)
            assert(remove())
            -- a view for a plugin that does not provide the service is guarded
            C:provide('view-probe', {g = function() return {} end, h = function() return {} end}, {contract = {methods = {
                g = {doc = 'g', expose = 'both', access = 'primary', result = {type = 'object'}},
                h = {doc = 'h', expose = 'remote', result = {type = 'object'}},
            }}})
            local view = OTHER:service('view-probe')
            assert(view ~= nil and rawequal(view, OTHER:service('view-probe')), 'views are stable per provider')
            local ok2, err2 = pcall(view.h, view)
            assert(not ok2 and err2.code == 'method_not_found', tostring(err2))
            VIEW = view
        "#).await;
        // a peer's work cannot use the view to reach a primary-only operation
        let deny: mare_shared::authority::Grant = std::rc::Rc::new(|_, _, access| access == "peer");
        let run = host.lua().load("return pcall(VIEW.g, VIEW)").into_function().unwrap();
        let (ok, err): (bool, mlua::Value) = mare_shared::authority::scope(deny, run.call_async(())).await.unwrap();
        let code = match err { mlua::Value::Table(t) => t.get::<String>("code").unwrap(), other => format!("{other:?}") };
        assert!(!ok && code == "denied", "{code}");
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
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        global(&host, "L", host.service_table("llm").unwrap());
        exec(&host, "P = C:inject('llm')").await;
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
            L.select_model = function(self, caller, ref, opts)
                if ref == 'faux/echo2' then error('model refused by the provider', 0) end
                return select(self, caller, ref, opts)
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
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        exec(
            &host,
            r#"
            RUNS = 0
            C:provide('slow-release', {reg = function() return function()
                RUNS = RUNS + 1; mare.task.sleep(50)
            end end}, {contract = {methods = {reg = {doc = 'r', expose = 'both', registration = true}}}})
            HELD = C:call_service('slow-release', 'reg', {}).registration_id
        "#,
        )
        .await;
        let caller: mlua::AnyUserData = host.lua().globals().get("C").unwrap();
        let id: String = eval(&host, "return HELD").await;
        let (first, second) = tokio::join!(
            host.kernel.release_registration(&caller, &id),
            host.kernel.release_registration(&caller, &id)
        );
        assert_eq!([first.unwrap(), second.unwrap()].iter().filter(|released| **released).count(), 1);
        assert_eq!(eval::<i64>(&host, "return RUNS").await, 1);
        host.shutdown().await;
    })
    .await
}
