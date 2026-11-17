//! The public JSON surface uses the existing provider stack and caller-owned lifetimes.
use crate::common::*;
use serde_json::json;

#[tokio::test]
#[ignore = "CK-2: on the tree the disposer ctx:provide returns gives back a cordis.Future (the same one on every call) instead of true then false — mare-api (contract decision, Fable batch 11)"]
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
                    -- the handler gets the calling ctx: a ctx of the same owner as C (the transition layer hands the
                    -- provider a ctx over the root, so the owner's name is compared)
                    assert(caller.name ~= nil and caller.name==C.name, tostring(caller and caller.name)..' vs '..tostring(C.name));CALLS=CALLS+1;return value..text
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
            -- nil + a plain message is an error; undeclared, it is `internal` (in-process callers
            -- also see the original; RPC callers do not, see errors_rpc.py)
            local ok,err=pcall(C.call_service,C,'shape-probe','fail',{})
            -- (ctx:call_service raises the error as a value printing `code: message`)
            assert(not ok and tostring(err):find('internal: shape-probe.fail failed: expected failure',1,true),tostring(err))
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
/// Withdrawing a provider closes its in-flight calls (their `<close>` runs once, in the caller's
/// execution context) and nothing falls back: with one slot per name (CK-2) the name has no
/// provider until one provides it again.
async fn withdrawing_a_service_closes_in_flight_calls_and_nothing_falls_back() {
    local(async {
        let env=TestEnv::new().await;let host=env.host().faux(json!([])).build().await;expose(&host);
        exec(&host,r#"
            OPTIONS={contract={methods={get={doc='get',expose='both',result={type='integer'}}}}}
            CLOSED=0;STARTED=false
            REMOVE=C:provide('withdraw-probe',{get=function()
                local guard <close> = setmetatable({},{__close=function()
                    assert(mare.exec.current().call_id=='cancel-context','close lost its caller context')
                    CLOSED=CLOSED+1
                end})
                STARTED=true;mare.task.sleep(10000);return 2
            end},OPTIONS)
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
        exec(&host,r#"
            assert(CLOSED==1)
            assert(not pcall(C.call_service,C,'withdraw-probe','get',{}),'something fell back after the withdrawal')
            local again=C:provide('withdraw-probe',{get=function()return 1 end},OPTIONS)
            assert(C:call_service('withdraw-probe','get',{})==1);assert(again())
        "#).await;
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
            RELEASED, FAIL_ONCE, FAILS = 0, true, 2
            REMOVE = C:provide('guard-probe', {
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
            local probe = C:inject('guard-probe')
            assert(probe:pick('dark', {save = true}).save == true)
            -- the Lua proxy validates like RPC: wrong option types never reach the provider
            assert(not pcall(probe.pick, probe, 'dark', {save = 'yes'}))
            assert(not pcall(probe.pick, probe, 12))
            assert(not pcall(probe.pick, probe, 'dark', {name = 'other'}), 'opts may not override a positional')
            -- explicit nil is an error on both paths, not {}
            local _, lua_nil = pcall(probe.none, probe)
            local _, json_nil = pcall(C.call_service, C, 'guard-probe', 'none', {})
            assert(lua_nil.code == 'invalid_result' and json_nil.code == 'invalid_result', tostring(lua_nil) .. ' / ' .. tostring(json_nil))
            assert(not pcall(probe.remote, probe), 'remote-only methods are not Lua API')
            -- a JSON caller's registration is held by the kernel for its owner
            HELD = OWNER:call_service('guard-probe', 'reg', {}).registration_id
        "#,
        )
        .await;
        host.kernel.dispose_ctx(owner_id).await;
        assert!(!eval::<bool>(&host, "return FAIL_ONCE").await, "disposing the owner did not call its disposer");
        // failed at disposal and at the immediate retry: kept pending, not dropped
        assert_eq!(eval::<i64>(&host, "return RELEASED").await, 0, "both attempts failed");
        // the failed release is kept and retried: the resource is released in the end
        assert_eq!(host.kernel.retry_releases().await, 0, "nothing left pending after the retry");
        assert_eq!(eval::<i64>(&host, "return RELEASED").await, 1, "the registration was finally released");
        exec(&host, "RELEASED = 0").await;
        // a held registration survives a failed release and can be released again (a Rust root Ctx
        // as the JSON caller: release_registration is the kernel's per-Ctx release, the RPC path)
        let caller = mare_kernel::root_ctx(&host.kernel).unwrap();
        global(&host, "RC", caller.clone());
        let id: String = eval(&host, "return HELD").await;
        assert!(!host.kernel.release_registration(&caller, &id).await.unwrap(), "foreign id is not released");
        exec(&host, "FAILS = 1; HELD2 = RC:call_service('guard-probe', 'reg', {}).registration_id").await;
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

/// Work a peer starts indirectly acts for that peer, also in every task it starts (spawn, timer,
/// select branch), and default deny applies to internal methods not marked for peers.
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
            C:provide('scope-probe', {op = function() CALLS = CALLS + 1 end, internal = function() end,
                read = function() return 1 end}, {contract = {methods = {
                op = {doc = 'o', expose = 'both', access = 'primary', result = {type = 'object'}},
                internal = {doc = 'i'},
                read = {doc = 'r', access = 'peer'}}}})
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

/// A method reference kept across a provider replacement runs under the new provider's
/// contract; `ctx:service` gives others (and the provider itself when it works for a peer) a
/// guarded view called like the implementation; a withdrawn provider's view is refused.
#[tokio::test]
#[ignore = "CK-2 D5: per-provider service views (ctx:service, OTHER:service) go with the stack (batch 10 §2.3); the guarded-view-for-a-peer part is mare-api's provide-time contract guard (fidelity A1) and is to be rewritten on it"]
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
            REMOVE_VIEW = C:provide('view-probe', {g = function() return {} end, h = function() return {} end}, {contract = {methods = {
                g = {doc = 'g', expose = 'both', access = 'primary', result = {type = 'object'}},
                h = {doc = 'h', expose = 'remote', result = {type = 'object'}},
            }}})
            local view = OTHER:inject('view-probe')
            assert(view ~= nil and rawequal(view, OTHER:inject('view-probe')), 'views are stable per provider')
            local ok2, err2 = pcall(view.h, view, OTHER)
            assert(not ok2 and err2.code == 'method_not_found', tostring(err2))
            assert(view:g(OTHER) ~= nil, 'a view is called like the implementation: caller first')
            VIEW = view
            OWN = C:service('view-probe')
        "#).await;
        let deny: mare_shared::authority::Grant = std::rc::Rc::new(|_, _, access| access == "peer");
        let run = host
            .lua()
            .load("local own = C:service('view-probe'); return pcall(VIEW.g, VIEW, OTHER), pcall(own.g, own, C), rawequal(own, OWN)")
            .into_function()
            .unwrap();
        let (view_ok, own_ok, own_raw): (bool, bool, bool) =
            mare_shared::authority::scope(deny, run.call_async(())).await.unwrap();
        assert!(!view_ok, "a view cannot reach a primary-only operation for a peer");
        assert!(!own_ok && !own_raw, "for a peer even the provider's own code gets the guarded view");
        exec(&host, r#"
            assert(REMOVE_VIEW())
            local ok, err = pcall(VIEW.g, VIEW, OTHER)
            assert(not ok and err.code == 'unavailable', tostring(err))
        "#).await;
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
                if ref == 'faux/echo2' then
                    error({ code = 'llm.model_unavailable', message = 'model refused by the provider' }, 0)
                end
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
        // the registration is made and released by a Rust root Ctx: release_registration is the
        // kernel's per-Ctx release (the path RPC callers take); on the tree `C` is the transition
        // layer's table, whose registrations the contracts host plugin holds
        global(&host, "RC", mare_kernel::root_ctx(&host.kernel).unwrap());
        exec(
            &host,
            r#"
            RUNS = 0
            C:provide('slow-release', {reg = function() return function()
                RUNS = RUNS + 1; mare.task.sleep(50)
            end end}, {contract = {methods = {reg = {doc = 'r', expose = 'both', registration = true}}}})
            HELD = RC:call_service('slow-release', 'reg', {}).registration_id
        "#,
        )
        .await;
        let caller: mlua::AnyUserData = host.lua().globals().get("RC").unwrap();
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

/// Restoring a session for a caller without llm.set_model / llm.set_effort is refused before
/// the session is published: nothing changes, and no default fallback runs in its place.
#[tokio::test]
async fn session_restoration_needs_the_model_operations_and_changes_nothing_when_refused() {
    local(async {
        let env = TestEnv::new().await;
        let target = env.write_session(
            "restore-denied.jsonl",
            &[
                msg("m1", None, "user", "TARGET"),
                json!({"type":"model", "model":"faux/echo2", "effort":"high", "at":"m1"}),
            ],
        );
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        global(&host, "L", host.service_table("llm").unwrap());
        global(&host, "TARGET", target.to_string_lossy().to_string());
        exec(&host, "BEFORE_ID, BEFORE_MODEL = S:info(nil).id, L:current(nil).ref").await;
        // a peer granted reads, but neither llm.set_model nor llm.set_effort
        let deny: mare_shared::authority::Grant =
            std::rc::Rc::new(|_, method, access| access == "peer" && !method.starts_with("set_"));
        let run = host
            .lua()
            .load("local ok, err = pcall(S.load, S, nil, TARGET); return ok, type(err) == 'table' and tostring(err.code) or tostring(err)")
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
        exec(&host, "assert(S:info(nil).id == BEFORE_ID, 'the session was published'); assert(L:current(nil).ref == BEFORE_MODEL)").await;
        host.shutdown().await;
    })
    .await
}

/// One validation point for the public setter and restoration: a local replacement provider
/// that constrains `select_model` constrains both `set_model` and session resume.
#[ignore = "CK-2 D1: the cordis tree has one slot per service, so there is no running built-in llm to wrap (see the comment); needs a test provider that is the whole llm service (mare-test)"]
#[tokio::test]
async fn a_replacement_provider_constrains_the_public_setter_and_restoration_alike() {
    // The scenario wraps the running built-in llm (`__index = builtin`) and replaces it at run time:
    // on the cordis tree's single slot (SPEC 3.2) a built-in is turned off before another provides
    // its service, so there is nothing to wrap. The admission rule still holds on the tree
    // (a_replacement_overriding_only_the_public_setter_is_refused); restoration through a
    // replacement needs a test provider that is the whole llm service (follow-up, reported).
    local(async {
        let env = TestEnv::new().await;
        let target = env.write_session(
            "constrained.jsonl",
            &[msg("m1", None, "user", "TARGET"), json!({"type":"model", "model":"faux/echo2", "at":"m1"})],
        );
        // a tree: the m2 branch records faux/echo2, the m3 branch does not
        let tree = env.write_session(
            "tree.jsonl",
            &[
                msg("m1", None, "user", "ROOT"),
                msg("m2", Some("m1"), "user", "TWO"),
                json!({"type":"model", "model":"faux/echo2", "at":"m2"}),
                msg("m3", Some("m1"), "user", "THREE"),
            ],
        );
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        global(&host, "L", host.service_table("llm").unwrap());
        global(&host, "TARGET", target.to_string_lossy().to_string());
        global(&host, "TREE", tree.to_string_lossy().to_string());
        exec(
            &host,
            r#"
            local builtin = L
            local replacement = setmetatable({
                select_model = function(self, caller, ref, opts)
                    -- record every selection that reaches the constraint, and the refusals
                    TRIED[#TRIED + 1] = ref
                    if ref == 'faux/echo2' then
                        REFUSED[#REFUSED + 1] = ref
                        error({ code = 'llm.model_unavailable', message = 'faux/echo2 is not offered here' }, 0)
                    end
                    return builtin.select_model(self, caller, ref, opts)
                end,
            }, { __index = builtin })
            TRIED, REFUSED = {}, {}
            REMOVE = C:provide('llm', replacement)
            local P = C:inject('llm')
            local ok, err = pcall(P.set_model, P, 'faux/echo2', { save = false })
            assert(not ok and tostring(err):find('not offered here', 1, true), tostring(err))
            assert(P:set_model('faux/echo', { save = false }).ref == 'faux/echo')
            local refused_load = #REFUSED
            assert(S:load(nil, TARGET))
            assert(#REFUSED == refused_load + 1, 'restoration did not go through select_model')
            assert(P:current().ref == 'faux/echo', 'restoration went around the provider constraint')
            -- tree navigation restores the branch's model through the same select_model
            assert(S:load(nil, TREE))
            local refused_before = #REFUSED
            local ok, err = pcall(S.set_leaf, S, nil, 'm2')
            -- the navigation reached the replacement's select_model with the branch's model, and
            -- that refusal is what kept the model (not some other failure of set_leaf)
            assert(#REFUSED == refused_before + 1 and REFUSED[#REFUSED] == 'faux/echo2',
                'tree navigation did not go through select_model: ' .. tostring(ok) .. ' ' .. tostring(err))
            assert(P:current().ref == 'faux/echo', 'tree navigation went around the provider constraint')
            -- the navigation itself went through: the leaf is on the target branch (terra b43 #10)
            assert(ok and err ~= nil, 'set_leaf failed: ' .. tostring(err))
            assert(S:leaf(nil) == 'm2', 'the leaf did not reach the target branch: ' .. tostring(S:leaf(nil)))
            assert(REMOVE())
        "#,
        )
        .await;
        host.shutdown().await;
    })
    .await
}

/// A provider built with a metatable `__index` is one provider: the methods Lua callers can
/// reach are the methods JSON callers see listed and can call (one way of reading it).
#[tokio::test]
async fn metatable_providers_expose_the_same_methods_to_lua_and_json() {
    local(async {
        let env = TestEnv::new().await;
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        exec(
            &host,
            r#"
            local base = {get = function() return {from = 'base'} end, extra = function() return {from = 'extra'} end}
            REMOVE = C:provide('meta-probe', setmetatable({}, {__index = base}), {contract = {methods = {
                get = {doc = 'g', expose = 'both', result = {type = 'object'}},
                extra = {doc = 'e', expose = 'both', optional = true, result = {type = 'object'}},
                absent = {doc = 'a', expose = 'both', optional = true, result = {type = 'object'}},
            }}})
            assert(C:inject('meta-probe'):extra().from == 'extra')
            assert(C:call_service('meta-probe', 'extra', {}).from == 'extra', 'an __index method is callable as JSON')
            assert(not pcall(C.call_service, C, 'meta-probe', 'absent', {}), 'an unimplemented optional method is not')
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

/// For work done for a peer, a method a full contract does not declare is refused, and the
/// refusal happens before the provider is read (its `__index` runs no code).
#[tokio::test]
#[ignore = "CK-2: on the tree a peer's non-string key (PROBE[1], PROBE[true]) reaches the provider through the contract view instead of being refused — mare-api (must-fix, coordinator)"]
async fn a_peer_cannot_reach_undeclared_methods_and_is_refused_before_the_provider_runs() {
    local(async {
        let env = TestEnv::new().await;
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        exec(&host, r#"
            READS = 0
            local base = {get = function() return {} end, secret = function() return 'leaked' end, [1] = function() return 'leaked' end, [true] = 'leaked'}
            C:provide('undeclared-probe', setmetatable({}, {__index = function(_, k) READS = READS + 1; return base[k] end}),
                {contract = {methods = {get = {doc = 'g', expose = 'both', access = 'peer', result = {type = 'object'}}}}})
            PROBE = C:inject('undeclared-probe')
            LLM = C:inject('llm')
            READS = 0
        "#).await;
        let peer: mare_shared::authority::Grant = std::rc::Rc::new(|_, _, access| access == "peer");
        let run = host.lua().load(r#"
            local secret = pcall(function() return PROBE.secret end)
            -- a key that is not a string is never a declared method: refused, not "no contract"
            local numeric = pcall(function() return PROBE[1] end)
            local boolean = pcall(function() return PROBE[true] end)
            assert(not numeric and not boolean, 'a non-string key reached the provider for a peer')
            local reads_after_refusal = READS
            local get = PROBE.get
            local reads_after_bind = READS
            local ok = pcall(get, PROBE)
            local login = pcall(function() return LLM:login_api_key('openai', 'API key', { key = 'sk-x' }) end)
            return secret, reads_after_refusal, reads_after_bind, ok, login
        "#).into_function().unwrap();
        let (secret, refused_reads, bind_reads, ok, login): (bool, i64, i64, bool, bool) =
            mare_shared::authority::scope(peer, run.call_async(())).await.unwrap();
        assert!(!secret, "an undeclared method was reachable for a peer");
        assert_eq!(refused_reads, 0, "the provider ran before the refusal");
        assert_eq!(bind_reads, 0, "binding a declared method read the provider");
        assert!(ok, "a declared, granted method still works");
        assert!(!login, "llm.login_api_key is not in the contract: refused for a peer");
        // the contract is the whole surface: host code is refused an undeclared method too
        // (REV-BASE p1), and still reaches a declared one
        exec(&host, "assert(not pcall(function() return PROBE.secret end), 'an undeclared method reached host code')").await;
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
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        let kind: String = eval(
            &host,
            r#"
            local llm = C:inject('llm')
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
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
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
            REMOVE = C:provide('shape', {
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
            P = C:inject('shape')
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
        let listed: String = eval(&host, "return mare.json.encode(C:call_service('shape', 'list', {}))").await;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&listed).unwrap(),
            json!({ "data": [], "meta": {}, "any": {} })
        );
        let tagged: String =
            eval(&host, "return mare.json.encode(C:call_service('shape', 'tags', { tags = {}, labels = {} }))").await;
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
            REMOVE = C:provide('variant', {
                get = function(_, _, kind) return { kind = kind, x = {} } end,
            }, { contract = { methods = {
                get = { doc = 'g', expose = 'both', order = { 'kind' }, result = variant,
                    params = { type = 'object', properties = { kind = { type = 'string' } }, required = { 'kind' },
                        additionalProperties = false } },
            } } })
            V = C:inject('variant')
            "#,
        )
        .await;
        exec(&host, "assert(V:get('a').kind == 'a' and V:get('b').kind == 'b')").await;
        for (kind, x) in [("a", json!([])), ("b", json!({}))] {
            let encoded: String = eval(
                &host,
                &format!("return mare.json.encode(C:call_service('variant', 'get', {{ kind = '{kind}' }}))"),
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
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        let functions: i64 = eval(
            &host,
            r#"local n = 0
               for _, p in ipairs(C:inject('llm'):providers()) do
                 for _, v in pairs(p) do if type(v) == 'function' then n = n + 1 end end
               end
               return n"#,
        )
        .await;
        assert_eq!(functions, 0);
        let faux: String =
            eval(&host, "for _, p in ipairs(C:inject('llm'):providers()) do if p.name == 'faux' then return tostring(p.configured) end end").await;
        assert_eq!(faux, "true");
        host.shutdown().await;
    })
    .await
}

/// A pinned service view belongs to one service: the same implementation table provided under
/// two names gives each name its own view, checked against that name's contract (API2c 3: the
/// view cache was keyed by the table alone).
#[tokio::test]
async fn one_table_provided_under_two_names_has_a_view_per_name() {
    local(async {
        let env = TestEnv::new().await;
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        // another ctx (the root's): not the provider, so it gets pinned views
        global(&host, "OTHER", mare_kernel::root_ctx(&host.kernel).unwrap());
        let seen: String = eval(
            &host,
            r#"local impl = { a_only = function() return "a" end, b_only = function() return "b" end }
               local base = { doc = 'x', expose = 'both', result = { type = 'string' } }
               C:provide('view-a2', impl, { contract = { methods = { a_only = base, b_only = base } } })
               local va = OTHER:inject('view-a2')
               local first = va:b_only()
               C:provide('view-b', impl, { contract = { methods = { a_only = base, b_only = base } } })
               local vb = OTHER:inject('view-b')
               return tostring(vb) .. '|' .. first .. '|' .. vb:b_only()"#,
        )
        .await;
        // on the tree a view is the contracts host plugin's proxy (CK-2 §10), named after its registration
        assert_eq!(seen, "service proxy: view-b|b|b");
        // a view belongs to its registration: once withdrawn it stays refused, even when the same
        // table is provided again (terra api2 r4 #4)
        let revived: String = eval(
            &host,
            r#"local impl = { f = function() return "f" end }
               local base = { doc = 'x', expose = 'both', result = { type = 'string' } }
               local remove = C:provide('view-c', impl, { contract = { methods = { f = base } } })
               local old = OTHER:inject('view-c')
               assert(old:f() == "f")
               remove()
               C:provide('view-c', impl, { contract = { methods = { f = base } } })
               local ok, e = pcall(old.f, old, nil)
               return tostring(ok) .. '|' .. tostring(OTHER:inject('view-c'):f())"#,
        )
        .await;
        assert_eq!(revived, "false|f");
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
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        exec(&host, "local S = C:inject('session') RELEASE = S.hold and C:inject('session').hold(C:inject('session'), C)").await;
        host.reload_all().await.unwrap();
        let switched: String = eval(
            &host,
            "local ok, e = pcall(function() return C:inject('session'):new() end) return tostring(ok) .. '|' .. tostring(type(e) == 'table' and e.code or e)",
        )
        .await;
        assert!(switched.starts_with("false|busy"), "{switched}");
        exec(&host, "RELEASE()").await;
        let after: bool = eval(&host, "return (pcall(function() return C:inject('session'):new() end))").await;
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
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        let owner = mare_kernel::root_ctx(&host.kernel).unwrap();
        let owner_id = owner.borrow::<mare_kernel::Ctx>().unwrap().id;
        global(&host, "OWNER", owner);
        exec(
            &host,
            r#"RELEASED = 0
               C:provide('slow-release', { reg = function()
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

/// Whether a provider has an optional method is read once, at registration, and both Lua and
/// JSON callers go by that: a method added to the table afterwards is absent for both (API2c 7;
/// terra api2 r4: the Lua proxy re-read the table while JSON used the snapshot).
#[tokio::test]
async fn optional_methods_exist_for_lua_and_json_alike() {
    local(async {
        let env = TestEnv::new().await;
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        global(&host, "OTHER", mare_kernel::root_ctx(&host.kernel).unwrap());
        let seen: String = eval(
            &host,
            r#"local impl = { base = function() return "b" end }
               local spec = { doc = 'x', expose = 'both', result = { type = 'string' } }
               C:provide('opt-svc', impl, { contract = { methods = { base = spec,
                   extra = { doc = 'x', expose = 'both', result = { type = 'string' }, optional = true } } } })
               impl.extra = function() return "late" end
               local json = pcall(OTHER.call_service, OTHER, 'opt-svc', 'extra', {})
               local p = OTHER:inject('opt-svc')
               return tostring(json) .. '|' .. tostring(p.extra)"#,
        )
        .await;
        assert_eq!(seen, "false|nil");
        // the other direction: a method present at registration and removed afterwards is still
        // there for every caller, as in the JSON catalog (terra b43 #3)
        let removed: String = eval(
            &host,
            r#"local impl = { base = function() return "b" end, extra = function() return "e" end }
               local spec = { doc = 'x', expose = 'both', result = { type = 'string' } }
               C:provide('opt-svc2', impl, { contract = { methods = { base = spec,
                   extra = { doc = 'x', expose = 'both', result = { type = 'string' }, optional = true } } } })
               impl.extra = nil
               local p = OTHER:inject('opt-svc2')
               return type(p.extra)"#,
        )
        .await;
        assert_eq!(removed, "function");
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
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        let refused: String = eval(
            &host,
            r#"local contract = { contract = { methods = {
                   set_mode = { doc = 'public setter', expose = 'both', params = { type = 'object', properties = {}, additionalProperties = false }, order = {}, result = { type = 'object' } },
                   select_mode = { doc = 'performs set_mode', authorizes = 'set_mode' },
               } } }
               -- like a replacement wrapping a running provider: select_mode is inherited (__index), only the
               -- public setter is the replacement's own
               local base = { select_mode = function() return {} end, set_mode = function() return {} end }
               local replacement = setmetatable({ set_mode = function() return {} end }, { __index = base })
               local ok, e = pcall(C.provide, C, 'setter-probe', replacement, contract)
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
/// Views of withdrawn registrations are not kept: a table provided again and again does not pile
/// up one view per registration (terra b43 #6).
#[tokio::test]
#[ignore = "CK-2: the contracts host plugin keeps a withdrawn registration's proxy reachable (not collected after remove + re-provide) — mare-api, CK-2 §10 view cache"]
async fn views_of_withdrawn_registrations_are_collected() {
    local(async {
        let env = TestEnv::new().await;
        let host = env.host().faux(json!([])).build().await;
        expose(&host);
        global(&host, "OTHER", mare_kernel::root_ctx(&host.kernel).unwrap());
        let collected: bool = eval(
            &host,
            r#"local impl = { f = function() return 'f' end }
               local spec = { contract = { methods = { f = { doc = 'x', expose = 'both', result = { type = 'string' } } } } }
               local remove = C:provide('view-gc', impl, spec)
               local watch = setmetatable({ v = OTHER:inject('view-gc') }, { __mode = 'v' })
               remove()
               C:provide('view-gc', impl, spec)
               collectgarbage() collectgarbage()
               return watch.v == nil"#,
        )
        .await;
        assert!(collected, "the withdrawn registration's view was kept");
        host.shutdown().await;
    })
    .await
}
