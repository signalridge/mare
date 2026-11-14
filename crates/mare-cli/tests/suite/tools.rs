//! Built-in tools through the tools service (pi tool tests: read/edit/write/ls, truncation,
//! bash exit codes; Codex tool cancellation).

use crate::common::*;
use serde_json::json;

mod shell_lifecycle;

/// Run one tool call through the tools service and return its result as JSON.
pub(super) async fn call(h: &mare_host::Host, name: &str, args: serde_json::Value) -> serde_json::Value {
    global(
        h,
        "CALL",
        mare_shared::lua::json_to_lua(h.lua(), &json!({ "id": "t1", "name": name, "arguments": args })).unwrap(),
    );
    let v: mlua::Value = eval(h, "return T:execute(nil, CALL, {})").await;
    mare_shared::lua::lua_to_json(h.lua(), v).unwrap()
}

pub(super) fn text(r: &serde_json::Value) -> String {
    match &r["content"] {
        serde_json::Value::String(s) => s.clone(),
        c => c.as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
    }
}

pub(super) async fn host(env: &TestEnv) -> std::sync::Arc<mare_host::Host> {
    let h = env.host().no_session().build().await;
    expose(&h);
    h
}

#[tokio::test]
async fn read_returns_plain_lines_with_offset_and_limit() {
    local(async {
        let env = TestEnv::new().await;
        let body: String = (1..=50).map(|i| format!("line {i}\n")).collect();
        std::fs::write(env.cwd.join("f.txt"), body).unwrap();
        let h = host(&env).await;
        let r = call(&h, "read", json!({ "path": "f.txt", "offset": 10, "limit": 3 })).await;
        let t = text(&r);
        assert!(t.starts_with("line 10\nline 11\nline 12\n"), "{t}");
        assert!(t.contains("continue with offset=13"), "{t}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn read_truncates_single_lines_over_2000_bytes_on_utf8_boundaries() {
    local(async {
        let env = TestEnv::new().await;
        let exact_2000 = "a".repeat(2000);
        let long_ascii = "b".repeat(2500);
        // 1998 ASCII bytes + 3-byte CJK char '中' (bytes 1998..2001) + trailing chars:
        // cutting at 2000 bytes must step back to 1998 without splitting '中'.
        let utf8_boundary_3 = format!("{}中trailing", "c".repeat(1998));
        // 1999 ASCII bytes + 4-byte emoji '🦀' (bytes 1999..2003) + trailing chars:
        // cutting at 2000 bytes must step back to 1999 without splitting '🦀'.
        let utf8_boundary_4 = format!("{}🦀trailing", "d".repeat(1999));
        let body = format!("{exact_2000}\n{long_ascii}\n{utf8_boundary_3}\n{utf8_boundary_4}\n");
        std::fs::write(env.cwd.join("long_lines.txt"), body).unwrap();

        let h = host(&env).await;
        let r = call(&h, "read", json!({ "path": "long_lines.txt" })).await;
        assert!(r["is_error"] != true, "{r}");
        let t = text(&r);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines.len(), 4, "{t}");
        assert_eq!(lines[0], exact_2000, "2000-byte line must not be truncated");
        assert_eq!(lines[1], format!("{} ... [line truncated at 2000 bytes]", "b".repeat(2000)));
        assert_eq!(lines[2], format!("{} ... [line truncated at 2000 bytes]", "c".repeat(1998)));
        assert_eq!(lines[3], format!("{} ... [line truncated at 2000 bytes]", "d".repeat(1999)));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn read_line_cap_follows_the_tools_option() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("long.txt"), format!("{}\nshort\n", "x".repeat(300))).unwrap();
        let h = env
            .host()
            .no_session()
            .config(json!({ "plugins": { "tools": { "read_max_line_bytes": 100 } } }))
            .build()
            .await;
        expose(&h);
        let r = call(&h, "read", json!({ "path": "long.txt" })).await;
        let t = text(&r);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines[0], format!("{} ... [line truncated at 100 bytes]", "x".repeat(100)), "{t}");
        assert_eq!(lines[1], "short", "{t}");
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
        call(&h, "read", json!({ "path": "e.txt" })).await;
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
async fn an_ambiguous_old_string_is_refused_with_ambiguous_edit_and_the_matching_lines() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = "[a]\nenabled=false\n[b]\nenabled=false\n";
        std::fs::write(env.cwd.join("config.txt"), cfg).unwrap();
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "config.txt" })).await;
        let r = call(
            &h,
            "edit",
            json!({ "path": "config.txt", "old_string": "enabled=false", "new_string": "enabled=true" }),
        )
        .await;
        assert_eq!(r["is_error"], true, "{r}");
        let t = text(&r);
        assert!(t.contains("ambiguous_edit") && t.contains("2 locations") && t.contains("2, 4"), "{t}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("config.txt")).unwrap(), cfg, "nothing changed");
        let ok = call(
            &h,
            "edit",
            json!({ "path": "config.txt", "old_string": "[b]\nenabled=false", "new_string": "[b]\nenabled=true" }),
        )
        .await;
        assert!(ok["is_error"] != true, "{ok}");
        assert_eq!(
            std::fs::read_to_string(env.cwd.join("config.txt")).unwrap(),
            "[a]\nenabled=false\n[b]\nenabled=true\n"
        );
        h.shutdown().await;
    })
    .await
}

// --- read before edit (SPEC §5.4) --------------------------------------------------------------

#[tokio::test]
async fn edit_without_a_prior_read_is_refused() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("g.txt"), "one\n").unwrap();
        let h = host(&env).await;
        let r = call(&h, "edit", json!({ "path": "g.txt", "old_string": "one", "new_string": "two" })).await;
        assert_eq!(r["is_error"], true, "{r}");
        assert!(text(&r).contains("not_observed"), "{r}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("g.txt")).unwrap(), "one\n");
        // after reading, the same edit goes through; a second edit needs no re-read
        call(&h, "read", json!({ "path": "g.txt" })).await;
        let ok = call(&h, "edit", json!({ "path": "g.txt", "old_string": "one", "new_string": "two" })).await;
        assert!(ok["is_error"] != true, "{ok}");
        let again = call(&h, "edit", json!({ "path": "g.txt", "old_string": "two", "new_string": "three" })).await;
        assert!(again["is_error"] != true, "{again}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("g.txt")).unwrap(), "three\n");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn edit_after_the_file_changed_on_disk_is_refused() {
    local(async {
        let env = TestEnv::new().await;
        let f = env.cwd.join("c.txt");
        std::fs::write(&f, "v1\n").unwrap();
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "c.txt" })).await;
        std::fs::write(&f, "v2 by someone else\n").unwrap();
        let r = call(&h, "edit", json!({ "path": "c.txt", "old_string": "v2", "new_string": "x" })).await;
        assert_eq!(r["is_error"], true, "{r}");
        assert!(text(&r).contains("changed since you read it"), "{r}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v2 by someone else\n");
        // overwriting with write is guarded the same way
        let w = call(&h, "write", json!({ "path": "c.txt", "content": "mine\n" })).await;
        assert_eq!(w["is_error"], true, "{w}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn apply_patch_respects_the_read_guard() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("p.txt"), "alpha\nbeta\n").unwrap();
        let h = host(&env).await;
        let patch = "*** Begin Patch\n*** Update File: p.txt\n@@\n alpha\n-beta\n+gamma\n*** End Patch";
        let refused = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert_eq!(refused["is_error"], true, "{refused}");
        assert!(text(&refused).contains("not_observed"), "{refused}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("p.txt")).unwrap(), "alpha\nbeta\n");
        call(&h, "read", json!({ "path": "p.txt" })).await;
        let ok = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert!(ok["is_error"] != true, "{ok}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("p.txt")).unwrap(), "alpha\ngamma\n");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn edits_are_atomic_and_keep_crlf_and_permissions() {
    local(async {
        let env = TestEnv::new().await;
        let f = env.cwd.join("w.txt");
        std::fs::write(&f, "a\r\nb\r\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "w.txt" })).await;
        let r = call(&h, "edit", json!({ "path": "w.txt", "old_string": "b", "new_string": "B" })).await;
        assert!(r["is_error"] != true, "{r}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "a\r\nB\r\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o640);
        }
        // replaced by rename: no temp files left behind next to the target
        let stray: Vec<_> = std::fs::read_dir(&env.cwd)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(stray.is_empty(), "{stray:?}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn write_creates_parent_directories() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        // a new file needs no prior read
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
                execute = function() STARTED = true; while true do mare.task.sleep(50) end end })
            STARTED, RESULT = false, nil
            mare.task.spawn(function() RESULT = T:execute(nil, { id = "s1", name = "stubborn", arguments = {} }, {}) end)
        "#,
        )
        .await;
        wait_until(WAIT_SECS, "the call to start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return STARTED").await }
        })
        .await;
        h.kernel.dispose_ctx(owner_id).await;
        wait_until(WAIT_SECS, "in-flight call to be cancelled", || {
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

// --- apply_patch: preflight, ordered commit, per-file outcomes (SPEC §5.4, dsh tool-fs/patch) ---

#[tokio::test]
async fn apply_patch_preflight_collects_every_problem_and_writes_nothing() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "one\n").unwrap();
        std::fs::write(env.cwd.join("b.txt"), "two\n").unwrap();
        std::fs::write(env.cwd.join("c.txt"), "three\n").unwrap();
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "a.txt" })).await;
        // b.txt was never read and c.txt changed on disk after its read: two refusals, and the
        // first (valid) file must not be written either
        call(&h, "read", json!({ "path": "c.txt" })).await;
        std::fs::write(env.cwd.join("c.txt"), "three!\n").unwrap();
        let patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** Update File: b.txt\n@@\n-two\n+TWO\n*** Update File: c.txt\n@@\n-three!\n+THREE\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert_eq!(r["is_error"], true, "{r}");
        let t = text(&r);
        assert!(t.contains("rejected before any change (2 problems)"), "{t}");
        assert!(t.contains("b.txt") && t.contains("c.txt") && t.contains("No files were modified"), "{t}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("a.txt")).unwrap(), "one\n");
        // a hunk that doesn't match is refused the same way
        let bad = "*** Begin Patch\n*** Update File: a.txt\n@@\n-nope\n+X\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": bad })).await;
        assert!(text(&r).contains("rejected before any change"), "{r}");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn apply_patch_stops_at_the_first_failed_file_without_rollback() {
    use std::os::unix::fs::PermissionsExt;
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "one\n").unwrap();
        std::fs::create_dir(env.cwd.join("sub")).unwrap();
        std::fs::write(env.cwd.join("sub/b.txt"), "two\n").unwrap();
        std::fs::write(env.cwd.join("c.txt"), "three\n").unwrap();
        let h = host(&env).await;
        for f in ["a.txt", "sub/b.txt", "c.txt"] {
            call(&h, "read", json!({ "path": f })).await;
        }
        // a real write failure on the second file: its directory turns read-only after preflight
        let sub = env.cwd.join("sub");
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(sub.join("probe"), "").is_ok() {
            // running as root: permissions don't stop writes
            std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
            h.shutdown().await;
            return;
        }
        let patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** Update File: sub/b.txt\n@@\n-two\n+TWO\n*** Update File: c.txt\n@@\n-three\n+THREE\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(r["is_error"], true, "{r}");
        assert!(text(&r).contains("Patch stopped at file 2 of 3"), "{r}");
        let statuses: Vec<&str> =
            r["details"]["outcomes"].as_array().unwrap().iter().map(|o| o["status"].as_str().unwrap()).collect();
        assert_eq!(statuses, ["completed", "failed", "skipped"], "{r}");
        assert_eq!(r["details"]["exact"], true, "a clean failure leaves the effect known");
        // no rollback: the first file stays written, the rest untouched
        assert_eq!(std::fs::read_to_string(env.cwd.join("a.txt")).unwrap(), "ONE\n");
        assert_eq!(std::fs::read_to_string(sub.join("b.txt")).unwrap(), "two\n");
        assert_eq!(std::fs::read_to_string(env.cwd.join("c.txt")).unwrap(), "three\n");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn edits_that_change_nothing_are_errors() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("n.txt"), "same\n").unwrap();
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "n.txt" })).await;
        let patch = "*** Begin Patch\n*** Update File: n.txt\n@@\n-same\n+same\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert_eq!(r["is_error"], true, "{r}");
        assert!(text(&r).contains("changes nothing"), "{r}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn concurrent_edits_of_one_file_are_queued() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("q.txt"), "a\nb\n").unwrap();
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "q.txt" })).await;
        // two edits started together: without the queue the second would see a stale version
        let both: String = eval(
            &h,
            r#"local res = {}
               local function go(i, old, new)
                 return mare.task.spawn(function()
                   res[i] = T:execute(nil, { id = "c" .. i, name = "edit",
                     arguments = { path = "q.txt", old_string = old, new_string = new } }, {})
                 end)
               end
               local t1, t2 = go(1, "a", "A"), go(2, "b", "B")
               t1:wait(); t2:wait()
               return tostring(res[1].is_error) .. "," .. tostring(res[2].is_error)"#,
        )
        .await;
        assert_eq!(both, "nil,nil", "{both}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("q.txt")).unwrap(), "A\nB\n");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn apply_patch_write_error_that_changed_the_file_is_unknown_and_inexact() {
    local(async {
        let mut env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "one\n").unwrap();
        std::fs::write(env.cwd.join("u.txt"), "unchanged line\n").unwrap();
        std::fs::write(env.cwd.join("c.txt"), "three\n").unwrap();
        // the write of u.txt changes the file, then errors (dsh execute.ts: I/O error + the file
        // no longer matches its pre-write version → unknown)
        env.set_var("MARE_TEST_FS_FAULT", "write-then-eio:u.txt");
        let h = host(&env).await;
        for f in ["a.txt", "u.txt", "c.txt"] {
            call(&h, "read", json!({ "path": f })).await;
        }
        exec(&h, r#"INEXACT = nil; C:on("fs/changes-inexact", function(ev) INEXACT = ev end)"#).await;
        let patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** Update File: u.txt\n@@\n-unchanged line\n+a much longer replacement line\n*** Update File: c.txt\n@@\n-three\n+THREE\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert_eq!(r["is_error"], true, "{r}");
        let statuses: Vec<&str> =
            r["details"]["outcomes"].as_array().unwrap().iter().map(|o| o["status"].as_str().unwrap()).collect();
        assert_eq!(statuses, ["completed", "unknown", "skipped"], "{r}");
        assert_eq!(r["details"]["exact"], false, "{r}");
        assert!(text(&r).contains("read it again before retrying"), "{r}");
        let ev: String = eval(&h, r#"return INEXACT and (INEXACT.tool .. " " .. table.concat(INEXACT.paths, ",")) or "none""#).await;
        assert!(ev.starts_with("apply_patch ") && ev.ends_with("u.txt") && !ev.contains(','), "{ev}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("c.txt")).unwrap(), "three\n", "skipped stays untouched");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn tools_get_the_call_id_as_an_idempotency_key() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let (id, key): (String, String) = eval(
            &h,
            r#"
            T:register(C, "keyed", {
                description = "x", parameters = { type = "object", properties = {} },
                execute = function(_, tctx) return tctx.call_id .. "|" .. tctx.idempotency_key end,
            })
            local r = T:execute(nil, { id = "call-42", name = "keyed", arguments = {} }, {})
            local text = type(r.content) == "string" and r.content or r.content[1].text
            return text:match("^(.-)|"), text:match("|(.*)$")
        "#,
        )
        .await;
        // --no-session has no crash recovery: tools dedupe external effects on this key (dsh callId)
        assert_eq!((id.as_str(), key.as_str()), ("call-42", "call-42"));
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn bash_runs_in_one_persistent_shell_that_resets_on_exit() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join("sub")).unwrap();
        let h = host(&env).await;
        // cwd, exported variables and functions carry over (dsh tool-bash-persistent)
        let r = call(&h, "bash", json!({ "command": "cd sub && export E2_X=kept && f() { echo fn; }" })).await;
        let t = text(&r);
        assert!(t.contains("working directory is now") && t.contains("[Command finished with exit code 0]"), "{t}");
        let r = call(&h, "bash", json!({ "command": "pwd -P; echo $E2_X; f" })).await;
        let t = text(&r);
        assert!(t.contains("/sub") && t.contains("kept") && t.contains("fn"), "{t}");
        // a non-zero status reports it and keeps the shell
        let r = call(&h, "bash", json!({ "command": "false" })).await;
        assert!(text(&r).contains("[Command finished with exit code 1]") && r["is_error"] == true, "{r}");
        // an explicit workdir runs in a temporary shell and leaves the persistent one alone
        let r = call(&h, "bash", json!({ "command": "pwd -P", "workdir": "/" })).await;
        assert_eq!(text(&r).lines().next().unwrap_or(""), "/", "{r}");
        let r = call(&h, "bash", json!({ "command": "echo ${E2_X:-gone}" })).await;
        assert!(text(&r).contains("kept"), "{r}");
        // exit: reset, not repaired; the model is told; the next call starts fresh
        let r = call(&h, "bash", json!({ "command": "exit 3" })).await;
        let t = text(&r);
        assert!(t.contains("[shell exited: code 3]") && t.contains("was reset"), "{t}");
        let r = call(&h, "bash", json!({ "command": "echo ${E2_X:-fresh}" })).await;
        assert!(text(&r).contains("fresh"), "{r}");
        // the directory disappears: back to the starting one, and the model is told
        std::fs::remove_dir(env.cwd.join("sub")).unwrap();
        let r = call(&h, "bash", json!({ "command": "pwd -P" })).await;
        let t = text(&r);
        assert!(t.contains("no longer exists") && !t.lines().next().unwrap_or("").ends_with("/sub"), "{t}");
        h.shutdown().await;
    })
    .await
}

/// An interrupted command in the persistent shell (Esc, SPEC §6.8.1 row 4) gets SIGINT first —
/// the hard stop's SIGTERM comes only after a second — and the shell is reset (SPEC §8.1:
/// cancellation resets, never repairs): the next call starts in the last directory with a fresh
/// environment.
#[cfg(unix)]
#[tokio::test]
async fn an_interrupted_persistent_shell_command_gets_sigint_and_the_next_call_keeps_the_directory() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join("sub")).unwrap();
        let h = host(&env).await;
        let r = call(&h, "bash", json!({ "command": "cd sub && export ESC_X=kept" })).await;
        assert!(text(&r).contains("[Command finished with exit code 0]"), "{r}");
        // the command answers SIGINT only: a stop that starts with SIGTERM never writes the file
        // `started` is written only once the traps are in place: a cancel that lands before them
        // would end the shell on the default SIGINT and never write `got_int` (a race under load)
        let cmd = "sh -c 'trap \"echo int > got_int; exit 0\" INT; trap \"\" TERM; touch started; while :; do sleep 0.05; done'";
        global(
            &h,
            "CALL",
            mare_shared::lua::json_to_lua(h.lua(), &json!({ "id": "t2", "name": "bash", "arguments": { "command": cmd } }))
                .unwrap(),
        );
        exec(
            &h,
            r#"TOK = mare.task.token(); RESULT = nil
               mare.task.spawn(function() RESULT = T:execute(nil, CALL, { cancel = TOK }) end)"#,
        )
        .await;
        let started = env.cwd.join("sub/started");
        wait_until(WAIT_SECS, "the command to start", || {
            let p = started.clone();
            async move { p.exists() }
        })
        .await;
        exec(&h, "TOK:cancel()").await;
        wait_until(WAIT_SECS, "the interrupted call to end", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return RESULT ~= nil").await }
        })
        .await;
        assert!(env.cwd.join("sub/got_int").exists(), "the interrupt reached the command as SIGINT");
        let v: mlua::Value = eval(&h, "return RESULT").await;
        let t = text(&mare_shared::lua::lua_to_json(h.lua(), v).unwrap());
        assert!(t.contains("[command aborted]") && t.contains("was reset"), "{t}");
        let r = call(&h, "bash", json!({ "command": "pwd -P; echo ${ESC_X:-fresh}" })).await;
        let t = text(&r);
        assert!(t.lines().next().unwrap_or("").ends_with("/sub") && t.contains("fresh"), "{t}");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn the_persistent_shell_sees_this_sessions_current_mare_variables() {
    local(async {
        let env = TestEnv::new().await;
        // an outer mare's value must never reach children (scrubbed, then injected)
        // SAFETY: env-dependent tests hold TestEnv's global lock
        unsafe { std::env::set_var("MARE_SESSION_MODEL", "outer/model") };
        let h = host(&env).await;
        let r = call(&h, "bash", json!({ "command": "echo \"model=$MARE_SESSION_MODEL\"" })).await;
        let first = text(&r).lines().next().unwrap_or("").to_string();
        assert!(first.starts_with("model=faux/") && !first.contains("outer"), "{r}");
        // the shell outlives a model switch; the next command sees the new value
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, r#"L:set_model(nil, "faux/echo2", { save = false })"#).await;
        let r = call(&h, "bash", json!({ "command": "echo \"model=$MARE_SESSION_MODEL\"" })).await;
        assert_eq!(text(&r).lines().next().unwrap_or(""), "model=faux/echo2", "{r}");
        unsafe { std::env::remove_var("MARE_SESSION_MODEL") };
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn spawned_commands_never_inherit_credential_shaped_variables() {
    local(async {
        let env = TestEnv::new().await;
        // SAFETY: env-dependent tests hold TestEnv's global lock
        unsafe {
            std::env::set_var("E2_TEST_TOKEN", "leak");
            std::env::set_var("E2_PLAIN", "kept");
        }
        let h = host(&env).await;
        let r = call(&h, "bash", json!({ "command": "echo \"${E2_TEST_TOKEN:-scrubbed} $E2_PLAIN\"" })).await;
        assert!(text(&r).contains("scrubbed kept"), "{r}");
        // an explicitly forwarded credential still arrives
        let v: String = eval(
            &h,
            r#"local r = mare.proc.run({ cmd = "sh", args = { "-c", "echo ${E2_TEST_TOKEN:-none}" },
                 env = { E2_TEST_TOKEN = "given" } }); return r.stdout"#,
        )
        .await;
        assert_eq!(v.trim(), "given");
        let v: String = eval(&h, "return mare.proc.env().E2_TEST_TOKEN or 'absent'").await;
        assert_eq!(v, "absent");
        unsafe {
            std::env::remove_var("E2_TEST_TOKEN");
            std::env::remove_var("E2_PLAIN");
        }
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn long_output_says_which_lines_are_shown_and_where_the_rest_is() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let r = call(&h, "bash", json!({ "command": "seq 1 5000" })).await;
        let t = text(&r);
        assert!(t.contains("[output truncated: showing lines 1-1000 and "), "{t}");
        let file = t.split("full output").nth(1).and_then(|s| s.split(": ").nth(1)).and_then(|s| s.split(']').next());
        let file = file.expect("names the full-output file");
        assert_eq!(std::fs::read_to_string(file).unwrap().lines().count(), 5000);
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn binary_files_and_binary_output_are_refused_or_cleaned_with_a_note() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("blob.bin"), b"\x7fELF\x02\x01\x01\0\0\0junk").unwrap();
        let h = host(&env).await;
        let r = call(&h, "read", json!({ "path": "blob.bin" })).await;
        assert!(
            r["is_error"] == true && text(&r).contains("ELF executable") && r["error_code"] == "binary_file",
            "{r}"
        );
        let r = call(&h, "bash", json!({ "command": "printf 'a\\000b\\001c\\n'" })).await;
        let t = text(&r);
        assert!(t.contains("binary data") && t.contains("abc") && !t.contains('\0'), "{t:?}");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn a_file_read_through_a_symlink_counts_as_read_for_its_real_path() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("real.txt"), "one\n").unwrap();
        std::os::unix::fs::symlink(env.cwd.join("real.txt"), env.cwd.join("link.txt")).unwrap();
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "link.txt" })).await;
        // keyed by file identity, not by the spelling of the path (dsh fs)
        let r = call(&h, "edit", json!({ "path": "real.txt", "old_string": "one", "new_string": "two" })).await;
        assert!(r["is_error"] != true, "{r}");
        // and the record follows the file through the atomic replace: a second edit needs no re-read
        let r = call(&h, "edit", json!({ "path": "link.txt", "old_string": "two", "new_string": "three" })).await;
        assert!(r["is_error"] != true, "{r}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("real.txt")).unwrap(), "three\n");
        assert!(
            std::fs::symlink_metadata(env.cwd.join("link.txt")).unwrap().file_type().is_symlink(),
            "the link stays a link"
        );
        h.shutdown().await;
    })
    .await
}

/// SPEC §8.1 "命令在等输入": stdin is empty (a reader gets EOF, the shell's control channel is
/// untouched), and a silent command comes back as "still running" with a hint when its output
/// ends like a question.
#[cfg(unix)]
#[tokio::test]
async fn commands_waiting_for_input_get_empty_stdin_and_a_stall_hint() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().config(json!({ "plugins": { "tools": { "stall_ms": 600 } } })).build().await;
        expose(&h);
        let r = call(&h, "bash", json!({ "command": "read x; echo rc=$?" })).await;
        assert!(text(&r).contains("rc=1"), "a stdin read gets EOF: {r}");
        let r = call(&h, "bash", json!({ "command": "echo still-works" })).await;
        assert!(text(&r).contains("still-works"), "the shell's control channel survived: {r}");
        let r = call(&h, "bash", json!({ "command": "printf 'Overwrite? [y/N] '; sleep 30" })).await;
        let t = text(&r);
        assert!(t.contains("no output for") && t.contains("background job"), "{t}");
        assert!(t.contains("waiting for input") && t.contains("stdin is empty"), "{t}");
        h.shutdown().await;
    })
    .await
}

// --- comparison-study batch two: typed refusals, bounded reads, chained patches ---

/// non-UTF-8 text is a typed `not_text` refusal; edits load at most `edit_max_bytes` (exactly at
/// the cap is fine); big files are read as a streamed window and still count as read
#[tokio::test]
async fn edits_refuse_non_text_and_oversized_files_and_big_reads_stream() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("latin1.txt"), b"caf\xe9\n").unwrap();
        std::fs::write(env.cwd.join("cap.txt"), format!("{}\n", "a".repeat(63))).unwrap(); // 64 bytes
        std::fs::write(env.cwd.join("over.txt"), format!("{}\n", "b".repeat(64))).unwrap(); // 65 bytes
        let big: String = (1..=50).map(|i| format!("line {i}\n")).collect();
        std::fs::write(env.cwd.join("big.txt"), &big).unwrap();
        let h = env
            .host()
            .no_session()
            .config(json!({ "plugins": { "tools": { "edit_max_bytes": 64, "read_stream_min_bytes": 32 } } }))
            .build()
            .await;
        expose(&h);
        let r = call(&h, "read", json!({ "path": "latin1.txt" })).await;
        assert!(r["is_error"] == true && r["error_code"] == "not_text", "{r}");
        let r = call(&h, "edit", json!({ "path": "latin1.txt", "old_string": "caf", "new_string": "x" })).await;
        assert!(r["is_error"] == true && text(&r).contains("not_text"), "{r}");

        call(&h, "read", json!({ "path": "cap.txt" })).await;
        let r =
            call(&h, "edit", json!({ "path": "cap.txt", "old_string": "aaa", "new_string": "c", "replace_all": true }))
                .await;
        assert!(r["is_error"] != true, "exactly at the cap: {r}");
        call(&h, "read", json!({ "path": "over.txt" })).await;
        let r =
            call(&h, "edit", json!({ "path": "over.txt", "old_string": "b", "new_string": "c", "replace_all": true }))
                .await;
        assert!(r["is_error"] == true && text(&r).contains("too_large"), "{r}");

        let r = call(&h, "read", json!({ "path": "big.txt", "offset": 10, "limit": 2 })).await;
        let t = text(&r);
        assert!(t.contains("line 10") && t.contains("line 11") && !t.contains("line 12\n"), "{t}");
        // the streamed window still recorded the whole file's version (what an edit checks)
        let same: bool = eval(
            &h,
            r#"local o = T:observation(nil, "big.txt")
               return o.hash == mare.crypto.sha256(mare.fs.read("big.txt")) and o.size == #mare.fs.read("big.txt")"#,
        )
        .await;
        assert!(same);
        h.shutdown().await;
    })
    .await
}

/// sections of one file chain (each sees the previous section's result); a move keeps the
/// mode; `a` → `./a` keeps the file; a move onto a hard link of itself removes only the source;
/// Add File onto an unread existing file is refused
#[cfg(unix)]
#[tokio::test]
async fn apply_patch_chains_one_files_sections_and_moves_safely() {
    use std::os::unix::fs::PermissionsExt;
    local(async {
        let env = TestEnv::new().await;
        let p = |n: &str| env.cwd.join(n);
        std::fs::write(p("f.txt"), "a\nb\nc\n").unwrap();
        std::fs::write(p("run.sh"), "echo hi\n").unwrap();
        std::fs::set_permissions(p("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(p("same.txt"), "x\n").unwrap();
        std::fs::write(p("h1.txt"), "old\n").unwrap();
        std::fs::hard_link(p("h1.txt"), p("h2.txt")).unwrap();
        std::fs::write(p("exists.txt"), "keep\n").unwrap();
        let h = host(&env).await;
        for f in ["f.txt", "run.sh", "same.txt", "h1.txt"] {
            call(&h, "read", json!({ "path": f })).await;
        }
        let patch = "*** Begin Patch\n*** Update File: f.txt\n@@\n-a\n+A\n*** Update File: f.txt\n@@\n-c\n+C\n\
                     *** Update File: run.sh\n*** Move to: bin/run.sh\n@@\n-echo hi\n+echo moved\n\
                     *** Update File: same.txt\n*** Move to: ./same.txt\n@@\n-x\n+y\n\
                     *** Update File: h1.txt\n*** Move to: h2.txt\n@@\n-old\n+new\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert!(r["is_error"] != true, "{r}");
        assert_eq!(std::fs::read_to_string(p("f.txt")).unwrap(), "A\nb\nC\n");
        let mode = std::fs::metadata(p("bin/run.sh")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "the moved file keeps its mode");
        assert!(!p("run.sh").exists());
        assert_eq!(std::fs::read_to_string(p("same.txt")).unwrap(), "y\n", "a move onto itself keeps the file");
        assert!(!p("h1.txt").exists() && std::fs::read_to_string(p("h2.txt")).unwrap() == "new\n");

        let add = "*** Begin Patch\n*** Add File: exists.txt\n+clobber\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": add })).await;
        assert!(r["is_error"] == true && text(&r).contains("not_observed"), "{r}");
        assert_eq!(std::fs::read_to_string(p("exists.txt")).unwrap(), "keep\n");
        h.shutdown().await;
    })
    .await
}

/// apply_patch simulates under the file lock: an edit of the same file that finished first is
/// not a "stale" failure, both changes land
#[tokio::test]
async fn apply_patch_and_edit_of_one_file_are_queued_not_stale() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("r.txt"), "one\ntwo\nthree\n").unwrap();
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "r.txt" })).await;
        let both: String = eval(
            &h,
            r#"local res = {}
               local e = mare.task.spawn(function()
                 res.e = T:execute(nil, { id = "e", name = "edit",
                   arguments = { path = "r.txt", old_string = "one", new_string = "ONE" } }, {})
               end)
               local p = mare.task.spawn(function()
                 res.p = T:execute(nil, { id = "p", name = "apply_patch", arguments = { input =
                   "*** Begin Patch\n*** Update File: r.txt\n@@\n-three\n+THREE\n*** End Patch" } }, {})
               end)
               e:wait(); p:wait()
               return tostring(res.e.is_error) .. "," .. tostring(res.p.is_error)"#,
        )
        .await;
        assert_eq!(both, "nil,nil", "{both}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("r.txt")).unwrap(), "ONE\ntwo\nTHREE\n");
        h.shutdown().await;
    })
    .await
}

/// The per-file lock holds across an atomic write: the writer renames a new file over the old one
/// (a new identity), and a caller that arrives after the rename still waits for the lock instead
/// of keying it by the new identity and running alongside (a flaky stale error on Linux CI).
#[tokio::test]
async fn the_file_lock_holds_across_an_atomic_rewrite() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("r.txt"), "one\n").unwrap();
        let h = host(&env).await;
        let order: String = eval(
            &h,
            r#"local log, tx, rx = {}, mare.task.channel()
               local a = mare.task.spawn(function()
                 T:with_file_lock(nil, { "r.txt" }, function()
                   mare.fs.write("r.txt", "two\n", { atomic = true })
                   log[#log + 1] = "a-wrote"
                   rx:recv()
                   log[#log + 1] = "a-done"
                 end)
               end)
               for _ = 1, 6000 do if #log > 0 then break end mare.task.sleep(10) end
               local b = mare.task.spawn(function()
                 T:with_file_lock(nil, { "r.txt" }, function() log[#log + 1] = "b" end)
               end)
               mare.task.sleep(100)
               tx:send(true)
               a:wait(); b:wait()
               return table.concat(log, ",")"#,
        )
        .await;
        assert_eq!(order, "a-wrote,a-done,b", "the second caller ran inside the first one's lock");
        h.shutdown().await;
    })
    .await
}

/// editing a hard-linked file updates the shared content (written in place, not renamed over)
#[cfg(unix)]
#[tokio::test]
async fn edits_of_a_hard_linked_file_keep_the_link() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("l1.txt"), "v1\n").unwrap();
        std::fs::hard_link(env.cwd.join("l1.txt"), env.cwd.join("l2.txt")).unwrap();
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "l1.txt" })).await;
        let r = call(&h, "edit", json!({ "path": "l1.txt", "old_string": "v1", "new_string": "v2" })).await;
        assert!(r["is_error"] != true, "{r}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("l2.txt")).unwrap(), "v2\n");
        h.shutdown().await;
    })
    .await
}

/// a file the sandbox can't read: apply_patch says so instead of leaking its content through a
/// "failed to find expected lines" error
#[cfg(unix)]
#[tokio::test]
async fn apply_patch_checks_reads_against_the_sandbox() {
    local(async {
        let env = TestEnv::new().await;
        let secret = env.home.path().join("secret.txt");
        std::fs::write(&secret, "token\n").unwrap();
        let h = host(&env).await;
        global(&h, "SECRET", secret.to_string_lossy().to_string());
        let msg: String = eval(
            &h,
            r#"mare.proc.sandbox.set_current({ level = "read-only", restrict_read = true })
               local r = T:execute(nil, { id = "s", name = "apply_patch", arguments = { input =
                 "*** Begin Patch\n*** Update File: " .. SECRET .. "\n@@\n-nope\n+x\n*** End Patch" } }, {})
               mare.proc.sandbox.set_current(nil)
               return type(r.content) == "string" and r.content or r.content[1].text"#,
        )
        .await;
        assert!(msg.contains("sandbox") && !msg.contains("expected lines"), "{msg}");
        h.shutdown().await;
    })
    .await
}

/// a flood in the persistent shell stays bounded in memory, the complete output is in the spill
/// file, and the end marker is still found (the shell keeps working)
#[cfg(unix)]
#[tokio::test]
async fn a_flooded_persistent_shell_stays_bounded() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .no_session()
            .config(json!({ "plugins": { "tools": { "shell_buffer_bytes": 65536 } } }))
            .build()
            .await;
        expose(&h);
        let r =
            call(&h, "bash", json!({ "command": "yes 0123456789 | head -c 3000000; echo; echo END-OF-FLOOD" })).await;
        let t = text(&r);
        let out = r["details"]["output"].as_str().unwrap();
        assert!(out.len() < 80_000 && out.contains("bytes omitted"), "bounded in memory: {}", out.len());
        assert!(
            t.contains("END-OF-FLOOD"),
            "the marker after the flood was found: {}",
            &t[t.len().saturating_sub(400)..]
        );
        let spill =
            t.split("full output").nth(1).and_then(|s| s.split(": ").nth(1)).map(|s| s.split(']').next().unwrap());
        let size = spill.and_then(|s| std::fs::metadata(s.trim()).ok()).map(|m| m.len()).unwrap_or(0);
        assert!(size >= 3_000_000, "the spill file holds everything: {size} ({spill:?})");
        let r = call(&h, "bash", json!({ "command": "echo still-here" })).await;
        assert!(text(&r).contains("still-here") && text(&r).contains("exit code 0"), "{r}");
        h.shutdown().await;
    })
    .await
}

/// spawned commands get a UTF-8 locale when the user's environment sets none, never overriding
/// one that is set. Checked on the environment mare hands the command, not on what the command
/// prints: commands run in a login shell, and a profile that exports LANG (the GitHub macOS and
/// Ubuntu runners do) rightly wins over both mare's default and the inherited value.
#[cfg(unix)]
#[tokio::test]
async fn commands_get_a_utf8_locale_only_when_none_is_set() {
    local(async {
        let mut env = TestEnv::new().await;
        // SAFETY: env-dependent tests hold TestEnv's global lock
        unsafe {
            for k in ["LANG", "LC_ALL", "LC_CTYPE"] {
                std::env::remove_var(k);
            }
        }
        let locale = |h: std::sync::Arc<mare_host::Host>| async move {
            let v: (Option<String>, Option<String>) =
                eval(&h, "local e = T:process_env(nil); return e.LANG, e.LC_CTYPE").await;
            h.shutdown().await;
            v
        };
        let want = if cfg!(target_os = "macos") { "en_US.UTF-8" } else { "C.UTF-8" };
        assert_eq!(locale(host(&env).await).await, (Some(want.into()), Some(want.into())));
        // the default reaches the command (GH_PAGER is set alongside it, and no profile touches it)
        let h = host(&env).await;
        let r = call(&h, "bash", json!({ "command": "echo \"gh=$GH_PAGER\"", "workdir": "." })).await;
        assert!(text(&r).contains("gh=cat"), "{r}");
        h.shutdown().await;
        for k in ["LANG", "LC_ALL", "LC_CTYPE"] {
            env.set_var(k, "fr_FR.ISO8859-1");
            assert_eq!(locale(host(&env).await).await, (None, None), "{k} set: inherited, not overridden");
            // SAFETY: as above
            unsafe { std::env::remove_var(k) };
        }
    })
    .await
}

/// SPEC §6.8.1: the persistent shell's internal markers never reach the output. `set -x` /
/// `set -v` left on by one command made the shell trace mare's wrapper line on its stderr —
/// `__MARE_BASH_START_…__` showed up and the END marker was missed (30 s stall, then a job).
#[cfg(unix)]
#[tokio::test]
async fn shell_tracing_never_leaks_the_persistent_shells_markers() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        for (on, off) in [("set -x", "set +x"), ("set -v", "set +v")] {
            call(&h, "bash", json!({ "command": on })).await;
            let t0 = std::time::Instant::now();
            let r = call(&h, "bash", json!({ "command": "echo traced-ok" })).await;
            let t = text(&r);
            assert!(!t.contains("__MARE_BASH"), "{on}: marker in the output:\n{t}");
            assert!(t.contains("traced-ok") && t.contains("[Command finished with exit code 0]"), "{on}: {t}");
            assert!(t0.elapsed() < std::time::Duration::from_secs(10), "{on}: the END marker was missed: {t}");
            call(&h, "bash", json!({ "command": off })).await;
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn managed_tool_timeout_preserves_forced_cancellation() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .no_session()
            .config(json!({"plugins":{"tools":{
                "timeout_ms": 10, "cancel_grace_ms": 20
            }}}))
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"
            TOKEN = mare.task.token()
            T:register(C, "managed", {
                description = "owns its timeout", parameters = { type = "object" },
                side_effect = "read", timeout_policy = "managed",
                execute = function()
                    ENTERED = true
                    while true do mare.task.sleep(20) end
                end,
            })
            CALL = mare.task.spawn(function()
                RESULT = T:execute(nil, {id="managed-call",name="managed",arguments={}}, {cancel=TOKEN})
            end)
        "#,
        )
        .await;
        wait_until(5, "managed tool execution", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return ENTERED == true").await }
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(eval::<bool>(&h, "return RESULT == nil").await, "managed execution used the pipeline wall clock");
        exec(&h, "TOKEN:cancel(); CALL:wait()").await;
        assert!(eval::<bool>(&h, "return RESULT.cancelled == true and RESULT.is_error == true").await);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn command_tools_apply_tools_env_include_and_exclude() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("CMD_TOOL_KEEP", "kept");
        env.set_var("CMD_TOOL_DROP", "dropped");
        env.set_var("CMD_TOOL_API_KEY", "included-secret");
        let h = env
            .host()
            .config(json!({
                "plugins": {
                    "tools": {
                        "env": {
                            "include": ["CMD_TOOL_API_KEY"],
                            "exclude": ["CMD_TOOL_DROP"],
                        }
                    }
                }
            }))
            .no_session()
            .build()
            .await;
        expose(&h);
        let (content, is_error): (String, bool) = eval(
            &h,
            r#"
            T:command(C, {
                name = "dump_env",
                description = "print env vars",
                readonly = true,
                command = { "env" },
            })
            local r = T:execute(nil, { id = "cmd-env-1", name = "dump_env", arguments = {} }, {})
            return tostring(r.content), r.is_error == true
            "#,
        )
        .await;
        assert!(!is_error, "env command failed: {content}");
        assert!(content.contains("CMD_TOOL_KEEP=kept"), "{content}");
        assert!(content.contains("CMD_TOOL_API_KEY=included-secret"), "{content}");
        assert!(!content.contains("CMD_TOOL_DROP=dropped"), "{content}");
        h.shutdown().await;
    })
    .await
}
