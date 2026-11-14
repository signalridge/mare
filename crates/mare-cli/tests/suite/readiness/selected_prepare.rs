//! A side-model provider prepares through the same public owner before primary model I/O.
use crate::common::*;
use serde_json::json;

async fn fixture(env: &TestEnv) -> std::sync::Arc<mare_host::Host> {
    let h = env
        .host()
        .no_session()
        .config(json!({"plugins":{"approvals":{
            "reviewer":"prepare-fixture", "review_all":true, "review_timeout_ms":2000
        }}}))
        .build()
        .await;
    expose(&h);
    global(&h, "L", h.service_table("llm").unwrap());
    exec(&h, r#"
        MODE='normal'; PREPARES=0; MAIN_SENT=0; REVIEW_SENT=0; BUILDS=0; CLOSED=0
        ENTER_TX,ENTER_RX=mare.task.channel(); HOLD_TX,HOLD_RX=mare.task.channel()
        L:register_provider(C, {name='prepare-primary', login={}, is_configured=function() return true end,
            models={{id='main',context_window=100000,max_output=1024}},
            prepare=function() PRIMARY_PREPARED=true end,
            stream=function()
                assert(PRIMARY_PREPARED and PREPARES > 0)
                MAIN_SENT=MAIN_SENT+1
                return {role='assistant',stop_reason='stop',content={{type='text',text='primary response'}}}
            end})
        L:register_provider(C, {name='prepare-review', login={}, is_configured=function() return true end,
            models={{id='review',context_window=100000,max_output=1024}},
            prepare=function(model)
                assert(model.ref == 'prepare-review/review')
                PREPARES=PREPARES+1
                if MODE=='permanent' then error({kind='auth',message='review credential revoked'},0) end
                if MODE=='transient' and PREPARES==1 or MODE=='exhausted' then
                    error({kind='server',message='review refresh temporarily unavailable',retryable=true,retry_after_ms=1},0)
                end
                if MODE=='hang' then
                    local cleanup <close> = setmetatable({}, {__close=function() CLOSED=CLOSED+1 end})
                    ENTER_TX:send(true)
                    HOLD_RX:recv() -- deliberately ignores the provider cancel argument
                    RESUMED=true
                end
            end,
            stream=function() REVIEW_SENT=REVIEW_SENT+1; error('admission must not send reviewer requests') end})
        L:set_model(nil,'prepare-primary/main',{save=false})
        C:on('request/build',function(req) BUILDS=BUILDS+1; return req end)
        C:inject('approvals'):register_reviewer('prepare-fixture',function() return {decision='deny'} end,{
            admit=function(cancel)
                return L:prepare(nil,L:resolve(nil,'prepare-review/review'),{cancel=cancel})
            end,
        })
        assert(L:ready(nil,L:resolve(nil,'prepare-review/review')))
    "#).await;
    h
}

#[tokio::test]
async fn selected_prepare_rejects_permanent_auth_before_primary_and_rechecks_next_prompt() {
    local(async {
        let env = TestEnv::new().await;
        let h = fixture(&env).await;
        exec(&h, "MODE='permanent'").await;
        let failed = h.prompt("must not send", json!({})).await.unwrap();
        assert_eq!(failed["not_sent"], true, "{failed}");
        assert!(failed["error"].as_str().unwrap().contains("review credential revoked"), "{failed}");
        let counters: (i64, i64, i64, i64) = eval(&h, "return PREPARES, MAIN_SENT, REVIEW_SENT, BUILDS").await;
        assert_eq!(counters, (1, 0, 0, 0));
        exec(&h, "MODE='normal'").await;
        let normal = h.prompt("retry after fixing credentials", json!({})).await.unwrap();
        assert_eq!(normal["text"], "primary response", "{normal}");
        assert_eq!(eval::<i64>(&h, "return PREPARES").await, 2);
        assert_eq!(eval::<String>(&h, "return L:current(nil).ref").await, "prepare-primary/main");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn selected_prepare_uses_existing_transient_backoff_and_cached_token_budget() {
    local(async {
        let env = TestEnv::new().await;
        let h = fixture(&env).await;
        for (mode, expected) in [("transient", 2), ("exhausted", 3)] {
            global(&h, "NEXT_MODE", mode);
            exec(&h, "MODE=NEXT_MODE; PREPARES=0").await;
            let result = h.prompt("prepare side provider first", json!({})).await.unwrap();
            assert_eq!(result["text"], "primary response", "{result}");
            assert_eq!(eval::<i64>(&h, "return PREPARES").await, expected);
        }
        assert_eq!(eval::<i64>(&h, "return MAIN_SENT").await, 2);
        assert_eq!(eval::<i64>(&h, "return REVIEW_SENT").await, 0);
        assert_eq!(eval::<String>(&h, "return L:current(nil).ref").await, "prepare-primary/main");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn selected_prepare_cancel_and_deadline_close_uncooperative_provider_scope() {
    local(async {
        let env = TestEnv::new().await;
        let h = fixture(&env).await;
        exec(&h, "MODE='hang'").await;
        let host = h.clone();
        let prompt = tokio::task::spawn_local(async move { host.prompt("cancel admission", json!({})).await });
        exec(&h, "ENTER_RX:recv()").await;
        h.abort().await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), prompt).await.unwrap().unwrap().unwrap();
        assert!(result["error"].as_str().is_some_and(|e| e.contains("abort")), "{result}");
        assert_eq!(eval::<i64>(&h, "return MAIN_SENT+REVIEW_SENT+BUILDS").await, 0);
        assert_eq!(eval::<i64>(&h, "return CLOSED").await, 1);
        let timed_out = h.prompt("admission deadline", json!({})).await.unwrap();
        assert_eq!(timed_out["not_sent"], true, "{timed_out}");
        assert!(timed_out["error"].as_str().is_some_and(|e| e.contains("admission timeout")), "{timed_out}");
        assert_eq!(eval::<i64>(&h, "return MAIN_SENT+REVIEW_SENT+BUILDS").await, 0);
        exec(&h, "ENTER_RX:recv(); assert(CLOSED==2 and not RESUMED)").await;
        exec(
            &h,
            r#"
            local ok,reason=L:prepare(nil,L:resolve(nil,'prepare-review/review'),{timeout_ms=20})
            assert(not ok and reason:find('timed out',1,true),tostring(reason))
            ENTER_RX:recv()
            assert(CLOSED==3 and not RESUMED)
            HOLD_TX:send(true)
            assert(not RESUMED)
        "#,
        )
        .await;
        h.shutdown().await;
    })
    .await
}
