//! Issue #1130: tokens billed by conversation (`purpose = "agent"`) attempts that never become a
//! published assistant message must still reach `/usage` totals (and so the headless
//! `settled.usage.cost`, which is the usage plugin's running total).
//!
//! Reference behaviour (no matching reference test): Codex records the usage of an incomplete
//! response (`codex-rs/core/src/session/turn.rs:3541-3549`) and of a completed response that is
//! retried (`turn.rs:4002-4015`, `TokenUsageContext::SpendingOnly`).

use super::*;

/// Registers provider `att/m` ($1 per 1M input, $2 per 1M output, the given context window) whose
/// `stream` runs `body` (Lua statements; `CALLS` counts attempts) and selects it.
async fn scripted_agent_model(h: &mare_host::Host, context_window: u64, body: &str) {
    exec(
        h,
        &format!(
            r#"
            CALLS = 0
            L:register_provider({{ provider = "att", is_configured = function() return true end,
                models = {{ {{ model_id = "m", name = "Att", context_window = {context_window}, max_output = 4096,
                    cost = {{ input = 1, output = 2, cache_read = 0, cache_write = 0 }} }} }},
                stream = function()
                    CALLS = CALLS + 1
                    {body}
                end }})
            assert(L:set_model("att/m"))"#
        ),
    )
    .await;
}

async fn totals(h: &mare_host::Host) -> (i64, i64, i64, f64) {
    eval(h, "local t = U:totals(); return CALLS, t.input, t.output, t.cost").await
}

async fn host(env: &TestEnv, cfg: Value) -> std::sync::Arc<mare_host::Host> {
    let h = env.host().builtins(&["usage"]).faux(json!([])).config(cfg).build().await;
    expose(&h);
    global(&h, "U", h.service_table("usage").unwrap());
    global(&h, "L", h.service_table("llm").unwrap());
    h
}

fn fast_retries() -> Value {
    json!({ "plugins": { "llm": { "retries": 1, "retry_base_ms": 1, "retry_max_ms": 1 } } })
}

/// Case 2 of the issue: an empty reply that reported usage is retried; both attempts were billed,
/// and a resume recounts the same totals.
#[tokio::test]
async fn issue1130_agent_empty_reply_retry_keeps_the_empty_attempts_usage() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, fast_retries()).await;
        scripted_agent_model(
            &h,
            100000,
            r#"if CALLS == 1 then return { role = "assistant", stop_reason = "stop", content = {},
                    usage = { input = 1000, output = 10, cache_read = 0, cache_write = 0 } } end
                return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } },
                    usage = { input = 2000, output = 20, cache_read = 0, cache_write = 0 } }"#,
        )
        .await;
        let _ = h.prompt("question", json!({})).await;
        let (calls, input, output, cost) = totals(&h).await;
        assert_eq!(calls, 2, "the empty reply must be retried once");
        assert_eq!(
            (input, output),
            (3000, 30),
            "both billed attempts (1000+2000 input, 10+20 output) must be in /usage; cost={cost}"
        );
        h.shutdown().await;
        let h = env.host().builtins(&["usage"]).faux(json!([])).resume().build().await;
        global(&h, "U", h.service_table("usage").unwrap());
        let resumed: (i64, i64) = eval(&h, "local t = U:totals(); return t.input, t.output").await;
        assert_eq!(resumed, (3000, 30), "a resume must recount the retried attempt too");
        h.shutdown().await;
    })
    .await
}

/// Case 1 of the issue: thinking used the whole output budget (`length`, reasoning only).
#[tokio::test]
async fn issue1130_agent_thinking_exhausted_reply_keeps_its_usage() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, fast_retries()).await;
        scripted_agent_model(
            &h,
            100000,
            r#"return { role = "assistant", stop_reason = "length",
                    content = { { type = "reasoning", text = "thinking ..." } },
                    usage = { input = 1000, output = 4096, cache_read = 0, cache_write = 0 } }"#,
        )
        .await;
        let _ = h.prompt("question", json!({})).await;
        let (calls, input, output, cost) = totals(&h).await;
        assert_eq!(calls, 1, "a thinking-exhausted reply is not retried");
        assert_eq!((input, output), (1000, 4096), "the billed attempt must be in /usage; cost={cost}");
        h.shutdown().await;
    })
    .await
}

/// Case 3 of the issue: a silent context overflow (`stop` with input above the window).
#[tokio::test]
async fn issue1130_agent_silent_context_overflow_keeps_its_usage() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, fast_retries()).await;
        scripted_agent_model(
            &h,
            1000,
            r#"if CALLS == 1 then return { role = "assistant", stop_reason = "stop",
                    content = { { type = "text", text = "overflowed" } },
                    usage = { input = 5000, output = 10, cache_read = 0, cache_write = 0 } } end
                return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } },
                    usage = { input = 20, output = 2, cache_read = 0, cache_write = 0 } }"#,
        )
        .await;
        let _ = h.prompt("question", json!({})).await;
        let (calls, input, output, cost) = totals(&h).await;
        assert!(
            input >= 5000,
            "the overflowed attempt's 5000 billed input tokens must be in /usage: calls={calls} input={input} output={output} cost={cost}"
        );
        h.shutdown().await;
    })
    .await
}

/// Case 4 of the issue: the primary model fails with reported usage, the fallback answers.
#[tokio::test]
async fn issue1130_agent_fallback_keeps_the_failed_primarys_usage() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, json!({ "fallback_models": ["att-fb/m"] })).await;
        scripted_agent_model(
            &h,
            100000,
            r#"error({ message = "quota exhausted", kind = "quota", retryable = false,
                    usage = { input = 1000, output = 1, cache_read = 0, cache_write = 0 } })"#,
        )
        .await;
        exec(
            &h,
            r#"L:register_provider({ provider = "att-fb", is_configured = function() return true end,
                models = { { model_id = "m", name = "Fb", context_window = 100000, max_output = 4096,
                    cost = { input = 1, output = 2, cache_read = 0, cache_write = 0 } } },
                stream = function()
                    return { role = "assistant", stop_reason = "stop", content = { { type = "text", text = "done" } },
                        usage = { input = 2000, output = 2, cache_read = 0, cache_write = 0 } }
                end })"#,
        )
        .await;
        let _ = h.prompt("question", json!({})).await;
        let (calls, input, output, cost) = totals(&h).await;
        assert_eq!(calls, 1, "the primary is tried once (non-retryable)");
        assert_eq!(
            (input, output),
            (3000, 3),
            "primary (1000/1) and fallback (2000/2) were both billed and must be in /usage; cost={cost}"
        );
        h.shutdown().await;
    })
    .await
}
