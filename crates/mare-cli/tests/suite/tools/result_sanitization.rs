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
            C.cordis:on("tool/result", function(result, call, next)
                if call.name == "sanitize-probe" then
                    error("INTERNAL_LISTENER_SECRET: token=secret-123\nstack traceback:\n\tinternal.lua:42")
                end
                return next()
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
