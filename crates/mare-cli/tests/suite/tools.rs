//! Built-in tools through the tools service (pi tool tests: read/edit/write/ls, truncation,
//! bash exit codes; Codex tool cancellation).

use crate::common::*;
use serde_json::json;

/// Run one tool call through the tools service and return its result as JSON.
async fn call(h: &mare_host::Host, name: &str, args: serde_json::Value) -> serde_json::Value {
    global(
        h,
        "CALL",
        mare_shared::lua::json_to_lua(h.lua(), &json!({ "id": "t1", "name": name, "arguments": args })).unwrap(),
    );
    let v: mlua::Value = eval(h, "return T:execute(nil, CALL, {})").await;
    mare_shared::lua::lua_to_json(h.lua(), v).unwrap()
}

fn text(r: &serde_json::Value) -> String {
    match &r["content"] {
        serde_json::Value::String(s) => s.clone(),
        c => c.as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
    }
}

async fn host(env: &TestEnv) -> std::sync::Arc<mare_host::Host> {
    let h = env.host().no_session().build().await;
    expose(&h);
    h
}

#[tokio::test]
async fn read_returns_anchored_lines_with_offset_and_limit() {
    local(async {
        let env = TestEnv::new().await;
        let body: String = (1..=50).map(|i| format!("line {i}\n")).collect();
        std::fs::write(env.cwd.join("f.txt"), body).unwrap();
        let h = host(&env).await;
        let r = call(&h, "read", json!({ "path": "f.txt", "offset": 10, "limit": 3 })).await;
        let t = text(&r);
        let lines: Vec<&str> = t.lines().filter(|l| l.contains('|')).collect();
        assert_eq!(lines.len(), 3, "{t}");
        let hash = mare_edit::hashline::line_hash("line 10");
        assert!(lines[0].starts_with(&format!("10:{hash}|line 10")), "{t}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn read_of_an_image_returns_an_image_block() {
    local(async {
        let env = TestEnv::new().await;
        // 1×1 transparent PNG
        const PNG: [u8; 67] = [
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
            0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00,
            0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d,
            0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        std::fs::write(env.cwd.join("dot.png"), PNG).unwrap();
        let h = host(&env).await;
        let r = call(&h, "read", json!({ "path": "dot.png" })).await;
        assert!(r["is_error"] != true, "{r}");
        assert!(r["content"].as_array().is_some_and(|c| c.iter().any(|b| b["type"] == "image")), "{r}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn replace_edit_rejects_missing_and_ambiguous_text() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("e.txt"), "a\nb\na\n").unwrap();
        let h = host(&env).await;
        let missing = call(&h, "edit", json!({ "path": "e.txt", "old_string": "zzz", "new_string": "y" })).await;
        let ambiguous = call(&h, "edit", json!({ "path": "e.txt", "old_string": "a", "new_string": "y" })).await;
        let no_file = call(&h, "edit", json!({ "path": "nope.txt", "old_string": "a", "new_string": "y" })).await;
        for r in [&missing, &ambiguous, &no_file] {
            assert_eq!(r["is_error"], true, "{r}");
        }
        assert_eq!(std::fs::read_to_string(env.cwd.join("e.txt")).unwrap(), "a\nb\na\n", "failed edits change nothing");
        let ok = call(&h, "edit", json!({ "path": "e.txt", "old_string": "b", "new_string": "B" })).await;
        assert!(text(&ok).contains("(+1 -1)"), "{ok}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn write_creates_parent_directories() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let r = call(&h, "write", json!({ "path": "deep/er/new.txt", "content": "hi\n" })).await;
        assert!(r["is_error"] != true, "{r}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("deep/er/new.txt")).unwrap(), "hi\n");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn ls_limit_notes_the_remaining_entries() {
    local(async {
        let env = TestEnv::new().await;
        for i in 0..12 {
            std::fs::write(env.cwd.join(format!("f{i:02}")), "").unwrap();
        }
        let h = host(&env).await;
        let t = text(&call(&h, "ls", json!({ "limit": 5 })).await);
        assert!(t.contains("[… 7 more entries]"), "{t}");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn bash_reports_a_nonzero_exit_as_an_error_with_output() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let r = call(&h, "bash", json!({ "command": "echo out; echo err >&2; exit 3" })).await;
        assert_eq!(r["is_error"], true, "{r}");
        let t = text(&r);
        assert!(t.contains("out") && t.contains("err") && t.contains('3'), "{t}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn command_tools_are_not_readonly_by_default() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let readonly: bool =
            eval(&h, r#"T:command(C, { name = "fmt", description = "format", command = { "true" } }) return T:readonly(nil, "fmt")"#)
                .await;
        assert!(!readonly);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn structured_results_share_one_truncation_budget() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let (total, truncated): (usize, bool) = eval(
            &h,
            r#"
            T:register(C, "big", {
                description = "x", parameters = { type = "object", properties = {} },
                execute = function()
                    return { content = { { type = "text", text = string.rep("line\n", 10000) },
                                         { type = "text", text = string.rep("more\n", 10000) } } }
                end,
            })
            local r = T:execute(nil, { id = "1", name = "big", arguments = {} }, {})
            local n = 0
            for _, b in ipairs(r.content) do n = n + #b.text end
            return n, r.truncated == true
        "#,
        )
        .await;
        assert!(truncated && total <= 52 * 1024, "structured results bypassed truncation ({total} bytes)");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn disposing_a_tools_owner_cancels_its_calls_in_flight() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let owner = mare_kernel::root_ctx(&h.kernel).unwrap();
        let owner_id = owner.borrow::<mare_kernel::Ctx>().unwrap().id;
        global(&h, "O", owner);
        exec(
            &h,
            r#"
            -- ignores its cancel token: cut off after the grace period
            T:register(O, "stubborn", { description = "x", parameters = { type = "object", properties = {} },
                side_effect = "read", idempotent = true,
                execute = function() while true do mare.task.sleep(50) end end })
            RESULT = nil
            mare.task.spawn(function() RESULT = T:execute(nil, { id = "s1", name = "stubborn", arguments = {} }, {}) end)
        "#,
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        h.kernel.dispose_ctx(owner_id).await;
        wait_until(6, "in-flight call to be cancelled", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return RESULT ~= nil and RESULT.cancelled == true").await }
        })
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn tool_timeout_cancels_the_call_and_reports_tool_timeout() {
    local(async {
        let env = TestEnv::new().await;
        let h =
            env.host().no_session().config(json!({ "plugins": { "tools": { "cancel_grace_ms": 100 } } })).build().await;
        expose(&h);
        // a cooperative tool stops when its token is cancelled; a stubborn one is cut off after
        // the grace period — both come back as tool_timeout (dsh timeout-policy)
        exec(
            &h,
            r#"local params = { type = "object", properties = {} }
               T:register(C, "polite", { description = "x", parameters = params, timeout_ms = 100,
                 side_effect = "read", idempotent = true,
                 execute = function(_, t) t.cancel:wait(); POLITE_SAW_CANCEL = true; return "stopped" end })
               T:register(C, "stubborn", { description = "x", parameters = params, timeout_ms = 100,
                 side_effect = "read", idempotent = true,
                 execute = function() while true do mare.task.sleep(20) end end })"#,
        )
        .await;
        let polite = call(&h, "polite", json!({})).await;
        let stubborn = call(&h, "stubborn", json!({})).await;
        for r in [&polite, &stubborn] {
            assert_eq!(r["error_code"], "tool_timeout", "{r}");
            assert_eq!(r["is_error"], true, "{r}");
        }
        assert!(eval::<bool>(&h, "return POLITE_SAW_CANCEL == true").await, "the token was not cancelled on timeout");
        h.shutdown().await;
    })
    .await
}
