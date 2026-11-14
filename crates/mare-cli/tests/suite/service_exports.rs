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
            local parameters={type='object',properties={text={type='string'}},required=mare.json.array({'text'}),additionalProperties=false}
            local function provide(value)
                return C:provide('export-probe',{echo=function(_,_,arguments)return arguments.text end},{
                    contract={required={'echo'}},exports={echo={parameters=parameters,result={type='string'},
                        handler=function(_,caller,arguments)
                            assert(caller==C);CALLS=CALLS+1;return value..arguments.text
                        end}}})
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
            assert(not pcall(C.provide,C,'bad-export',{echo=function()end},{contract={required={'echo'}},exports={
                echo={parameters={type='object',unknownKeyword=true},result={},handler=function()end}}}))
            assert(C:inject('bad-export')==nil,'failed declaration published a provider')
            local remove=C:provide('bad-result',{get=function()end},{contract={required={'get'}},exports={
                get={parameters={type='object'},result={type='integer'},handler=function()return 'wrong'end}}})
            assert(not pcall(C.call_service,C,'bad-result','get',{}))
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
            local function options(handler)
                return {contract={required={'get'}},exports={get={parameters={type='object'},result={type='integer'},handler=handler}}}
            end
            BASE=C:provide('withdraw-probe',{get=function()return 1 end},options(function()return 1 end))
            CLOSED=0;STARTED=false
            REMOVE=C:provide('withdraw-probe',{get=function()end},options(function()
                local guard <close> = setmetatable({},{__close=function()
                    assert(mare.exec.current().call_id=='cancel-context','close lost its caller context')
                    CLOSED=CLOSED+1
                end})
                STARTED=true;mare.task.sleep(10000);return 2
            end))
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
            local remove=C:provide('context-probe',{get=function()end},{contract={required={'get'}},exports={
                get={parameters={type='object'},result={type='string'},handler=function()
                    local current=mare.exec.current();return current and current.call_id or 'missing'
                end}}})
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
