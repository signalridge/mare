//! Auto-compaction pressure: what the local estimate counts toward the trigger.

use super::*;

/// Regression (#1129): encrypted reasoning payloads (Responses `encrypted_content`) are not
/// rendered at their size, so they must not push the trigger or the near-full warning, neither
/// under the local floor with provider usage nor on the estimate alone without it.
#[tokio::test]
async fn encrypted_reasoning_does_not_count_toward_auto_compaction() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("small.txt"), "small file\n").unwrap();
        let base = super::stages::overhead(&env).await;
        for reported in [true, false] {
            let cfg = json!({ "plugins": { "compact": {
                "threshold_tokens": base + 20000,
                "keep_recent_tokens": 1,
                "recent_user_tokens": 0,
                "stages": ["local"]
            } } });
            let h = env.host().builtins(&["compact", "usage", "provider-openai"]).faux(json!([])).config(cfg).no_session().build().await;
            expose(&h);
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "REPORTED", reported);
            exec(
                &h,
                &format!(
                    r###"
                    STARTED, APPROACHING = 0, 0
                    C.cordis:on("compact/started", function(ev)
                        if ev.reason == "auto" then STARTED = STARTED + 1 end
                    end)
                    C.cordis:on("compact/approaching", function() APPROACHING = APPROACHING + 1 end)
                    local base, turn = {base}, 0
                    local function usage(input, output)
                        if not REPORTED then return nil end
                        return {{ input = input, output = output, cache_read = 0, cache_write = 0 }}
                    end
                    L:provider("faux").stream = function(req, sink)
                        if req.purpose == "compact" then
                            return {{ role = "assistant", stop_reason = "stop", content = {{ {{ type = "text", text = "## Summary\nS" }} }} }}
                        end
                        turn = turn + 1
                        if turn == 1 then
                            local content = {{}}
                            for i = 1, 24 do
                                content[#content + 1] = {{
                                    type = "reasoning",
                                    text = "",
                                    native = {{ ["openai-responses"] = {{ item = {{
                                        type = "reasoning", id = "rs_" .. i, summary = mare.json.array(),
                                        encrypted_content = string.rep("A", 6558),
                                    }} }} }},
                                }}
                            end
                            content[#content + 1] = {{ type = "tool_call", id = "c1", name = "read", arguments = {{ path = "small.txt" }} }}
                            return {{ role = "assistant", stop_reason = "tool_use", content = content, usage = usage(base + 600, 400) }}
                        end
                        sink({{ type = "text_delta", delta = "done" }})
                        return {{ role = "assistant", stop_reason = "stop", content = {{ {{ type = "text", text = "done" }} }}, usage = usage(base + 1100, 10) }}
                    end
                    "###
                ),
            )
            .await;
            let res = h.prompt("inspect small.txt", json!({})).await.unwrap();
            assert!(res["error"].is_null(), "{res}");
            let (started, approaching): (i64, i64) = eval(&h, "return STARTED, APPROACHING").await;
            assert_eq!(started, 0, "24 encrypted payloads of 6558 bytes must not trigger compaction (reported={reported})");
            assert_eq!(approaching, 0, "nor the near-full warning (reported={reported})");
            h.shutdown().await;
        }
    })
    .await
}
