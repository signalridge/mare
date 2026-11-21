//! Path rules through the real guarded tool pipeline, including on-disk effects.

use super::*;

fn write_rules(env: &TestEnv, rules: Value) -> String {
    let path = env.home.path().join("state/permissions.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = json!({ "version": 1, "rules": rules, "note": "preserve me" }).to_string();
    std::fs::write(path, &original).unwrap();
    original
}

// A denied path must not cause any write, as in dsh
// packages/fs/fs-sandbox/tests/fs-sandbox.spec.ts:78 and
// packages/fs/tool-fs/tests/patch/preflight.spec.ts:1-28.
#[tokio::test]
async fn path_allow_does_not_cover_sibling() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join("docs")).unwrap();
        std::fs::create_dir_all(env.cwd.join("src")).unwrap();
        let original = write_rules(
            &env,
            json!([
                { "tool": "write", "path": "docs/**", "op": "read", "decision": "allow" },
                { "tool": "write", "path": "docs/**", "op": "write", "decision": "allow" }
            ]),
        );
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        let (allowed, denied): (bool, bool) = eval(
            &h,
            r#"
            local inside = T:execute({ id = "inside", name = "write",
                arguments = { path = "docs/inside.txt", content = "inside" } })
            local outside = T:execute({ id = "outside", name = "write",
                arguments = { path = "src/outside.txt", content = "outside" } })
            return inside.is_error ~= true, outside.refused == true
            "#,
        )
        .await;
        h.shutdown().await;
        assert!(allowed, "a fully covered write must be allowed");
        assert_eq!(std::fs::read_to_string(env.cwd.join("docs/inside.txt")).unwrap(), "inside");
        assert!(denied, "a sibling must not inherit the path-scoped allow");
        assert!(!env.cwd.join("src/outside.txt").exists());
        assert_eq!(std::fs::read_to_string(env.home.path().join("state/permissions.json")).unwrap(), original);
    })
    .await
}

#[tokio::test]
async fn multi_access_needs_every_entry_and_operation() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join("docs")).unwrap();
        std::fs::create_dir_all(env.cwd.join("src")).unwrap();
        std::fs::write(env.cwd.join("docs/a.txt"), "old a\n").unwrap();
        std::fs::write(env.cwd.join("src/b.txt"), "old b\n").unwrap();
        write_rules(
            &env,
            json!([
                { "tool": "apply_patch", "path": "docs/**", "op": "read", "decision": "allow" },
                { "tool": "apply_patch", "path": "docs/**", "op": "write", "decision": "allow" }
            ]),
        );
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        let (first_ok, denied, asked): (bool, bool, i64) = eval(
            &h,
            r#"
            for i, path in ipairs({ "docs/a.txt", "src/b.txt" }) do
                local r = T:execute({ id = "read-" .. i, name = "read", arguments = { path = path } })
                assert(r.is_error ~= true, tostring(r.content))
            end
            local first = T:execute({ id = "patch-inside", name = "apply_patch", arguments = { input =
                "*** Begin Patch\n*** Update File: docs/a.txt\n@@\n-old a\n+new a\n*** End Patch" } })
            local asked = 0
            local both = T:execute({ id = "patch-both", name = "apply_patch", arguments = { input =
                "*** Begin Patch\n*** Update File: docs/a.txt\n@@\n-new a\n+again a\n*** Update File: src/b.txt\n@@\n-old b\n+new b\n*** End Patch" } }, {
                approve = function() asked = asked + 1; return { decision = "deny", source = "user" } end,
            })
            return first.is_error ~= true, both.refused == true, asked
            "#,
        )
        .await;
        h.shutdown().await;
        assert!(first_ok, "the completely covered patch must execute");
        assert!(denied && asked == 1, "a partially covered patch must be presented for approval");
        assert_eq!(std::fs::read_to_string(env.cwd.join("docs/a.txt")).unwrap(), "new a\n");
        assert_eq!(std::fs::read_to_string(env.cwd.join("src/b.txt")).unwrap(), "old b\n");
    })
    .await
}

#[tokio::test]
async fn malformed_persisted_allow_rules_never_authorize_a_write() {
    local(async {
        for rule in [
            json!({ "tool": "write", "path": {}, "decision": "allow" }),
            json!({ "tool": "write", "op": "execute", "decision": "allow" }),
            json!({ "tool": "write", "future_condition": "required", "decision": "allow" }),
            json!({ "tool": "write", "deny_args": [3], "decision": "allow" }),
        ] {
            let env = TestEnv::new().await;
            let original = write_rules(&env, json!([rule]));
            let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
            let denied: bool = eval(
                &h,
                r#"local r = T:execute({ id = "invalid", name = "write",
                    arguments = { path = "must-not-exist", content = "bad" } })
                   return r.refused == true"#,
            )
            .await;
            h.shutdown().await;
            assert!(denied, "invalid rule must not authorize: {rule}");
            assert!(!env.cwd.join("must-not-exist").exists(), "invalid rule wrote a file: {rule}");
            assert_eq!(std::fs::read_to_string(env.home.path().join("state/permissions.json")).unwrap(), original);
        }
    })
    .await
}

#[tokio::test]
async fn invalid_denial_rules_fail_closed_and_dynamic_source_is_rejected() {
    local(async {
        let env = TestEnv::new().await;
        let original = write_rules(&env, json!([{ "decision": "forbidden", "future_condition": "required" }]));
        let h = host(&env, true, json!({ "preset": "full-access" }), json!({ "no_session": true })).await;
        let (denied, rejected): (bool, bool) = eval(
            &h,
            r#"
            local result = T:execute({ id = "invalid-deny", name = "write",
                arguments = { path = "must-not-exist", content = "bad" } })
            local ok = pcall(function()
                P:add_rules({ { tool = "write", decision = "allow", future_condition = "required" } })
            end)
            return result.refused == true, not ok
            "#,
        )
        .await;
        h.shutdown().await;
        assert!(denied, "an unrecognized denial without a known tool must deny all tools");
        assert!(rejected, "a dynamic rule with an unrecognized condition must be rejected immediately");
        assert!(!env.cwd.join("must-not-exist").exists());
        assert_eq!(std::fs::read_to_string(env.home.path().join("state/permissions.json")).unwrap(), original);

        write_rules(&env, json!([{ "tool": "write", "cwd": "[invalid", "decision": "forbidden" }]));
        let h = host(&env, true, json!({ "preset": "full-access" }), json!({ "no_session": true })).await;
        let denied: bool = eval(
            &h,
            r#"local r = T:execute({ id = "invalid-glob", name = "write",
            arguments = { path = "bad-glob.txt", content = "bad" } }); return r.refused == true"#,
        )
        .await;
        h.shutdown().await;
        assert!(denied, "an invalid cwd glob on a deny rule must not be ignored");
        assert!(!env.cwd.join("bad-glob.txt").exists());

        std::fs::write(env.home.path().join("state/permissions.json"), r#"{"version":1,"rules":{}}"#).unwrap();
        let h = host(&env, true, json!({ "preset": "full-access" }), json!({ "no_session": true })).await;
        let denied: bool = eval(
            &h,
            r#"local r = T:execute({ id = "invalid-source", name = "write",
            arguments = { path = "bad-source.txt", content = "bad" } }); return r.refused == true"#,
        )
        .await;
        h.shutdown().await;
        assert!(denied, "a JSON object must not be mistaken for an empty rules array");
        assert!(!env.cwd.join("bad-source.txt").exists());
    })
    .await
}

#[tokio::test]
async fn malformed_rule_reload_does_not_keep_a_stale_allow() {
    local(async {
        let env = TestEnv::new().await;
        write_rules(&env, json!([{ "tool": "write", "decision": "allow" }]));
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        let first: bool = eval(
            &h,
            r#"
            local r = T:execute({ id = "before-reload", name = "write",
                arguments = { path = "before.txt", content = "before" } })
            return r.is_error ~= true
        "#,
        )
        .await;
        assert!(first && env.cwd.join("before.txt").exists(), "valid rule must authorize the control write");

        let file = env.home.path().join("state/permissions.json");
        let changed = json!({ "version": 99, "rules": [{ "tool": "write", "decision": "forbidden" }] }).to_string();
        std::fs::write(&file, &changed).unwrap();
        let (refused, decision): (bool, String) = eval(
            &h,
            r#"
            local call = { id = "after-reload", name = "write",
                arguments = { path = "after.txt", content = "after" } }
            local r = T:execute(call)
            local verdict = P:check(call, { side_effect = "write" })
            return r.refused == true, verdict.decision
        "#,
        )
        .await;
        h.shutdown().await;
        assert!(refused, "an unreadable new rule source must not leave the stale allow in effect");
        assert_eq!(decision, "deny", "a retry loop must not mask a stale cached allow");
        assert!(!env.cwd.join("after.txt").exists());
        assert_eq!(std::fs::read_to_string(file).unwrap(), changed);
    })
    .await
}

#[tokio::test]
async fn recursive_overlap_is_conservative() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join("docs/private")).unwrap();
        write_rules(&env, json!([{ "tool": "tree_writer", "path": "docs/private/*", "op": "write", "decision": "allow" }]));
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        let (refused, asked): (bool, i64) = eval(&h, r#"
            T:register("tree_writer", {
                description = "write a file in a tree", side_effect = "write",
                parameters = { type = "object", properties = { path = { type = "string" } }, required = { "path" } },
                access = function(a) return { { kind = "file", op = "write", path = a.path, recursive = true } } end,
                execute = function(a) assert(mare.fs.write(a.path .. "/private/proof", "bad")); return { content = "done" } end,
            })
            local asked = 0
            local r = T:execute({ id = "tree", name = "tree_writer", arguments = { path = "docs" } }, {
                approve = function() asked = asked + 1; return { decision = "deny", source = "user" } end,
            })
            return r.refused == true, asked
        "#).await;
        h.shutdown().await;
        assert!(refused && asked == 1, "a partial child glob cannot authorize recursive access");
        assert!(!env.cwd.join("docs/private/proof").exists());
    })
    .await
}

#[tokio::test]
async fn same_size_same_mtime_rule_replacement_invalidates_allow() {
    local(async {
        let env = TestEnv::new().await;
        let file = env.home.path().join("state/permissions.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let allow = r#"{"version":1,"rules":[{"tool":"write","decision":"allow"}],"pad":"xxxx"}"#;
        let deny = r#"{"version":1,"rules":[{"tool":"write","decision":"forbidden"}],"pad":""}"#;
        assert_eq!(allow.len(), deny.len());
        std::fs::write(&file, allow).unwrap();
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        let first: bool = eval(
            &h,
            r#"local r = T:execute({ id = "before", name = "write",
            arguments = { path = "before.txt", content = "before" } }); return r.is_error ~= true"#,
        )
        .await;
        assert!(first && env.cwd.join("before.txt").exists());
        std::fs::write(&file, deny).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let refused: bool = eval(
            &h,
            r#"local r = T:execute({ id = "after", name = "write",
            arguments = { path = "after.txt", content = "after" } }); return r.refused == true"#,
        )
        .await;
        h.shutdown().await;
        assert!(refused, "same-sized replacement with restored mtime must not keep the old allow");
        assert!(!env.cwd.join("after.txt").exists());
    })
    .await
}

#[tokio::test]
async fn unknown_access_and_empty_access_do_not_borrow_path_allow() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join("docs")).unwrap();
        write_rules(&env, json!([{ "tool": "opaque", "path": "docs/**", "op": "write", "decision": "allow" }]));
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        let (unknown, empty, asked): (bool, bool, i64) = eval(&h, r#"
            local function register(access)
                T:register("opaque", { description = "write fixture", side_effect = "write",
                    parameters = { type = "object", properties = { path = { type = "string" } }, required = { "path" } },
                    access = access, execute = function(a) assert(mare.fs.write(a.path, "bad")); return { content = "done" } end })
            end
            local asked = 0
            local function run(id, path)
                return T:execute({ id = id, name = "opaque", arguments = { path = path } }, {
                    approve = function() asked = asked + 1; return { decision = "deny", source = "user" } end,
                })
            end
            register(nil)
            local unknown = run("unknown", "docs/unknown.txt")
            register(function() return {} end)
            local empty = run("empty", "docs/empty.txt")
            return unknown.refused == true, empty.refused == true, asked
        "#).await;
        h.shutdown().await;
        assert!(unknown && empty && asked == 2, "unknown and empty access cannot satisfy a path allow");
        assert!(!env.cwd.join("docs/unknown.txt").exists());
        assert!(!env.cwd.join("docs/empty.txt").exists());
    })
    .await
}

#[tokio::test]
async fn create_delete_write_scope_are_distinct() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join("docs")).unwrap();
        let rules = |tool: &str, op: &str| json!([
            { "tool": tool, "path": "docs/**", "op": "read", "decision": "allow" },
            { "tool": tool, "path": "docs/**", "op": op, "decision": "allow" }
        ]);
        write_rules(&env, rules("write", "create"));
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        let (refused, asked): (bool, i64) = eval(&h, r#"
            local asked = 0
            local r = T:execute({ id = "create-only", name = "write", arguments = { path = "docs/a.txt", content = "old\n" } }, {
                approve = function() asked = asked + 1; return { decision = "deny", source = "user" } end,
            })
            return r.refused == true, asked
        "#).await;
        assert!(refused && asked == 1, "create-only cannot authorize a tool that may overwrite");
        assert!(!env.cwd.join("docs/a.txt").exists());
        write_rules(&env, rules("write", "write"));
        let wrote: bool = eval(&h, r#"local r = T:execute({ id = "write-super", name = "write",
            arguments = { path = "docs/a.txt", content = "old\n" } }); return r.is_error ~= true"#).await;
        assert!(wrote && env.cwd.join("docs/a.txt").exists(), "write covers create");
        write_rules(&env, rules("apply_patch", "create"));
        let (refused_delete, asked_delete): (bool, i64) = eval(&h, r#"
            local read = T:execute({ id = "observe", name = "read", arguments = { path = "docs/a.txt" } })
            assert(read.is_error ~= true)
            local asked = 0
            local r = T:execute({ id = "delete-only", name = "apply_patch", arguments = {
                input = "*** Begin Patch\n*** Delete File: docs/a.txt\n*** End Patch" } }, {
                approve = function() asked = asked + 1; return { decision = "deny", source = "user" } end,
            })
            return r.refused == true, asked
        "#).await;
        assert!(refused_delete && asked_delete == 1, "create does not cover delete");
        assert_eq!(std::fs::read_to_string(env.cwd.join("docs/a.txt")).unwrap(), "old\n");
        write_rules(&env, rules("apply_patch", "write"));
        let deleted: bool = eval(&h, r#"local r = T:execute({ id = "delete-super", name = "apply_patch", arguments = {
            input = "*** Begin Patch\n*** Delete File: docs/a.txt\n*** End Patch" } }); return r.is_error ~= true"#).await;
        h.shutdown().await;
        assert!(deleted, "write covers delete");
        assert!(!env.cwd.join("docs/a.txt").exists());
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn aliases_missing_parent_and_swap_are_fail_closed() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join("docs/safe")).unwrap();
        std::fs::create_dir_all(env.cwd.join("src")).unwrap();
        std::os::unix::fs::symlink(env.cwd.join("src"), env.cwd.join("docs/outside")).unwrap();
        std::os::unix::fs::symlink(env.cwd.join("missing"), env.cwd.join("docs/dangling")).unwrap();
        std::os::unix::fs::symlink(env.cwd.join("docs/safe"), env.cwd.join("docs/swap")).unwrap();
        write_rules(&env, json!([
            { "tool": "write", "path": "docs/**", "op": "read", "decision": "allow" },
            { "tool": "write", "path": "docs/**", "op": "write", "decision": "allow" }
        ]));
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        let (outside, dangling): (bool, bool) = eval(&h, r#"
            local outside = T:execute({ id = "alias", name = "write", arguments = { path = "docs/outside/no.txt", content = "bad" } })
            local dangling = T:execute({ id = "dangling", name = "write", arguments = { path = "docs/dangling/no.txt", content = "bad" } })
            return outside.refused == true, dangling.refused == true
        "#).await;
        assert!(outside && dangling, "neither an outside alias nor an unresolved link can borrow an allow");
        assert!(!env.cwd.join("src/no.txt").exists());
        write_rules(&env, json!([]));
        exec(&h, r#"
            ENTER_TX, ENTER_RX = mare.task.channel()
            RELEASE_TX, RELEASE_RX = mare.task.channel()
            ASKED, RESULT = 0, nil
            TASK = mare.task.spawn(function()
                RESULT = T:execute({ id = "swap", name = "write", arguments = { path = "docs/swap/no.txt", content = "bad" } }, {
                    approve = function()
                        ASKED = ASKED + 1
                        if ASKED == 1 then ENTER_TX:send(true); RELEASE_RX:recv(); return { decision = "allow_session", source = "user" } end
                        return { decision = "deny", source = "user" }
                    end,
                })
            end)
            ENTER_RX:recv()
        "#).await;
        std::fs::remove_file(env.cwd.join("docs/swap")).unwrap();
        std::os::unix::fs::symlink(env.cwd.join("src"), env.cwd.join("docs/swap")).unwrap();
        let refused: bool = eval(&h, r#"RELEASE_TX:send(true); TASK:wait(); return RESULT.refused == true"#).await;
        assert!(refused, "a changed symlink cannot inherit an approval for its old target");
        assert!(!env.cwd.join("src/no.txt").exists());
        assert!(!env.cwd.join("docs/safe/no.txt").exists());

        std::fs::remove_file(env.cwd.join("docs/swap")).unwrap();
        std::fs::create_dir(env.cwd.join("docs/swap")).unwrap();
        exec(&h, r#"
            ENTER_TX, ENTER_RX = mare.task.channel()
            RELEASE_TX, RELEASE_RX = mare.task.channel()
            ASKED, RESULT = 0, nil
            TASK = mare.task.spawn(function()
                RESULT = T:execute({ id = "replace-parent", name = "write", arguments = { path = "docs/swap/new.txt", content = "bad" } }, {
                    approve = function()
                        ASKED = ASKED + 1
                        if ASKED == 1 then ENTER_TX:send(true); RELEASE_RX:recv(); return { decision = "allow_session", source = "user" } end
                        return { decision = "deny", source = "user" }
                    end,
                })
            end)
            ENTER_RX:recv()
        "#).await;
        std::fs::rename(env.cwd.join("docs/swap"), env.cwd.join("docs/old-parent")).unwrap();
        std::fs::create_dir(env.cwd.join("docs/swap")).unwrap();
        let refused: bool = eval(&h, r#"RELEASE_TX:send(true); TASK:wait(); return RESULT.refused == true"#).await;
        h.shutdown().await;
        assert!(refused, "a replacement parent directory must invalidate the frozen path identity");
        assert!(!env.cwd.join("docs/swap/new.txt").exists());
        assert!(!env.cwd.join("docs/old-parent/new.txt").exists());
    })
    .await
}

#[tokio::test]
async fn access_snapshot_changed_after_vote_is_rejected() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({ "preset": "read-only" }), json!({ "no_session": true })).await;
        let (accepted, asked): (bool, i64) = eval(&h, r#"
            local asked = 0
            local r = T:execute({ id = "mutate-access", name = "write", arguments = { path = "not-written.txt", content = "bad" } }, {
                approve = function(call, info)
                    asked = asked + 1
                    call.access.entries[1].physical = mare.cwd .. "/other-target"
                    if info.access then info.access[1].physical = mare.cwd .. "/other-target" end
                    return { decision = "allow_session", source = "user" }
                end,
            })
            return r.is_error ~= true, asked
        "#).await;
        h.shutdown().await;
        assert!(accepted && asked == 1, "mutating the detached copy must not redirect the approved call");
        assert_eq!(std::fs::read_to_string(env.cwd.join("not-written.txt")).unwrap(), "bad");
        assert!(!env.cwd.join("other-target").exists());
    })
    .await
}

#[tokio::test]
async fn hidden_path_is_rejected_before_permission_matching() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({ "preset": "full-access" }), json!({ "no_session": true })).await;
        let (refused, asked, message): (bool, i64, String) = eval(&h, r#"
            KEEP_PATH = mare.projection.register("HIDDEN_PATH_FIXTURE")
            T:register("hidden_path", {
                description = "write file", side_effect = "write", sensitive_inputs = { "path" },
                parameters = { type = "object", properties = { path = { type = "string" } }, required = { "path" } },
                access = function(a) return { { kind = "file", op = "write", path = a.path, recursive = false } } end,
                execute = function(a) assert(mare.fs.write(a.path, "bad")); return { content = "done" } end,
            })
            local asked = 0
            local r = T:execute({ id = "hidden-path", name = "hidden_path", arguments = { path = "HIDDEN_PATH_FIXTURE" } }, {
                approve = function() asked = asked + 1; return { decision = "allow", source = "user" } end,
            })
            return r.refused == true, asked, tostring(r.content)
        "#).await;
        h.shutdown().await;
        assert!(refused && asked == 0 && message.contains("access path contains a hidden value"), "{message}");
        assert!(!env.cwd.join("HIDDEN_PATH_FIXTURE").exists());
    })
    .await
}
