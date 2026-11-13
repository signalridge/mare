//! A real stdio server waits for an input callback longer than both tools/call budgets.
use super::*;

#[tokio::test]
async fn mcp_human_input_pauses_both_budgets_and_resumes_the_idle_timer() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "human-wait");
        let spec = with(fake.entry(json!({"tools": ["elicit", "elicit_slow"]})), json!({"name": "human-wait"}));
        let h = env.host().no_session().build().await;
        global(&h, "SPEC", mare_shared::lua::json_to_lua(h.lua(), &spec).unwrap());
        exec(
            &h,
            r#"
            CL = mare.mcp.connect(SPEC)
            ANSWER = "Ada"
            INPUT_OPEN = false
            RELEASE_INPUT = false
            mare.ui.input = function()
                INPUT_OPEN = true
                while not RELEASE_INPUT do mare.task.sleep(5) end
                INPUT_OPEN = false
                return ANSWER
            end
            EVENTS = mare.task.spawn(function()
                while true do
                    local e = CL:next_event()
                    if not e then return end
                    if e.type == "elicit" then
                        local name = mare.ui.input({title = e.params.message})
                        ANSWERED_AT = mare.task.clock()
                        CL:respond(e.id, name and {action = "accept", content = {name = name}} or {action = "cancel"})
                    end
                end
            end)
        "#,
        )
        .await;
        for (tool, cancel) in [("elicit", false), ("elicit", true), ("elicit_slow", false)] {
            global(&h, "TOOL", tool);
            global(&h, "CANCEL_INPUT", cancel);
            exec(
                &h,
                r#"
                DONE = false
                RELEASE_INPUT = false
                ANSWER = "Ada"
                if CANCEL_INPUT then ANSWER = nil end
                CALL = mare.task.spawn(function()
                    OK, RESULT = pcall(CL.call, CL, TOOL, {}, {timeout_ms = 100})
                    FINISHED_AT = mare.task.clock()
                    DONE = true
                end)
            "#,
            )
            .await;
            wait_until(5, "the server's blocking input callback", || {
                let h = h.clone();
                async move { eval::<bool>(&h, "return INPUT_OPEN").await }
            })
            .await;
            // 100ms idle and 1000ms total must both stop during the user's input.
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            assert!(!eval::<bool>(&h, "return DONE").await, "human input consumed the call budget");
            exec(&h, "RELEASE_INPUT = true").await;
            wait_until(5, "call completion after answering", || {
                let h = h.clone();
                async move { eval::<bool>(&h, "return DONE").await }
            })
            .await;
            if tool == "elicit_slow" {
                let (ok, error, active): (bool, String, f64) =
                    eval(&h, "return OK, tostring(RESULT), FINISHED_AT - ANSWERED_AT").await;
                assert!(!ok && error.contains("timed out after 100ms"), "{error}");
                assert!((50.0..500.0).contains(&active), "idle timer did not resume: {active}ms");
            } else {
                let (ok, action): (bool, String) =
                    eval(&h, "return OK, OK and RESULT.content[1].text or tostring(RESULT)").await;
                assert!(ok, "{action}");
                assert_eq!(action, if cancel { "cancel" } else { "accept" });
            }
        }
        exec(&h, "CL:close()").await;
        h.shutdown().await;
    })
    .await
}
