//! Regression test for LZ204: `tool/result` listener exceptions must not leak raw internal
//! error text or stack traces into model-visible tool failure content.

use crate::common::*;

#[tokio::test]
async fn tool_result_listener_error_does_not_leak_raw_exception_text() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (is_error, error_code, content): (bool, String, String) = eval(
            &h,
            r#"
            C.cordis:on("tool/result", function(data, ev)
                if data.call.name == "sanitize-probe" then
                    error("INTERNAL_LISTENER_SECRET: token=secret-123\nstack traceback:\n\tinternal.lua:42")
                end
                return ev.next()
            end)
            C.cordis:get("tools"):register("sanitize-probe", {
                description = "test",
                parameters = { type = "object", properties = {} },
                side_effect = "read",
                idempotent = true,
                execute = function() return { content = "ok" } end,
            })
            local r = C.cordis:get("tools"):execute({ id = "sanitize-1", name = "sanitize-probe", arguments = {} }, {})
            return r.is_error == true, tostring(r.error_code), tostring(r.content)
        "#,
        )
        .await;
        assert!(is_error, "throwing in tool/result must fail closed");
        assert_eq!(error_code, "tool_result_failed");
        assert_eq!(content, "Tool result post-processing failed.");
        assert!(
            !content.contains("INTERNAL_LISTENER_SECRET")
                && !content.contains("secret-123")
                && !content.contains("stack traceback"),
            "raw listener exception text leaked into tool/result content: {content}"
        );
        h.shutdown().await;
    })
    .await
}

// Like dsh's post-execute around listener: packages/core/agent-loop/tests/interception.spec.ts:761.
#[tokio::test]
async fn native_user_tool_after_observes_and_rewrites_a_faux_tool_result() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("after-probe.txt"), "original tool result").unwrap();
        let plugins = env.home.path().join("config/plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("native-probe.lua"),
            r#"return { name = "native-probe", inject = { "agent" }, apply = function(ctx)
  mare._after_count = 0
  mare._request_count = 0
  ctx:on("request/build", function(req, ev)
    mare._request_count = mare._request_count + 1
    return ev.next(req)
  end)
  ctx:on("tool/after", function(data, ev)
    mare._after_count = mare._after_count + 1
    mare._after_original = data.result.content
    mare._after_tool = data.call.name
    mare._after_op_type = type(data.operation)
    data.result = "rewritten tool result"
    return ev.next(data)
  end)
end }"#,
        )
        .unwrap();
        let script = serde_json::json!([
            { "tool_calls": [{ "id": "after-1", "name": "read", "arguments": { "path": "after-probe.txt" } }] },
            { "text": "done" }
        ]);
        let h = env
            .host()
            .faux(script)
            .config(serde_json::json!({ "plugins": { "permissions": { "enabled": true } } }))
            .user_plugins()
            .no_session()
            .build()
            .await;
        let mut cursor = h.kernel.open_cursor(std::sync::Arc::new(|_| Some(true)));
        let turn = h.prompt("go", serde_json::json!({})).await.unwrap();
        assert!(turn["error"].is_null(), "{turn}");
        let mut tool_result = None;
        while let Ok(Some(rec)) = cursor.try_recv() {
            if let mare_kernel::CursorRecord::Event { event, .. } = rec
                && event.name == "item/completed"
                && event.payload["item"]["type"] == "tool_call"
            {
                assert!(tool_result.is_none(), "expected one tool result");
                tool_result = Some(event.payload["item"].clone());
            }
        }
        let tool_result = tool_result.expect("the faux turn must execute the tool");
        assert_eq!(tool_result["call"]["name"], "read", "{tool_result}");
        assert_eq!(tool_result["result_status"], "success", "{tool_result}");
        let (requests, count, original, name, op_type): (i64, i64, String, String, String) = eval(
            &h,
            r#"return mare._request_count or 0, mare._after_count or 0, tostring(mare._after_original),
                     tostring(mare._after_tool), tostring(mare._after_op_type)"#,
        )
        .await;
        assert_eq!(requests, 2, "the active native plugin must receive request/build");
        assert_eq!(count, 1, "the native tool/after listener must run exactly once");
        assert!(original.contains("original tool result"), "{original}");
        assert_eq!(name, "read");
        assert_eq!(op_type, "table");
        assert!(tool_result["message"]["content"].to_string().contains("rewritten tool result"), "{tool_result}");
        h.shutdown().await;
    })
    .await;
}

/// The permissions and context listeners pass `tool/after`'s full arguments (result, call, operation)
/// on to a later listener, which gets the rewritten result and the same call and operation.
#[tokio::test]
async fn native_tool_after_listeners_pass_the_full_arguments_on() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .config(serde_json::json!({ "plugins": {
                "permissions": { "enabled": true }, "context": { "enabled": true }
            } }))
            .no_session()
            .build()
            .await;
        expose(&h);
        let (calls, call_id, op_budget, content): (i64, String, i64, String) = eval(
            &h,
            r#"
            local calls, seen_id, seen_budget = 0, "", -1
            C.cordis:on("tool/after", function(data, ev)
                calls = calls + 1
                seen_id = data.call.id
                seen_budget = data.operation.max_bytes
                assert(data.result.content == "original")
                data.result = { content = "rewritten result" }
                return ev.next(data)
            end)
            local out = C.cordis:get("bus"):waterfall("tool/after", {
                result = { content = "original" },
                call = { id = "full-1", name = "read" },
                operation = { max_bytes = 4096 },
            })
            return calls, seen_id, seen_budget, out.result.content
            "#,
        )
        .await;
        assert_eq!(calls, 1, "the later listener must be reached through the built-in listeners");
        assert_eq!(call_id, "full-1");
        assert_eq!(op_budget, 4096, "the operation must be passed on unchanged");
        assert_eq!(content, "rewritten result");
        h.shutdown().await;
    })
    .await;
}
