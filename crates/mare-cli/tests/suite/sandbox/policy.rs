//! Sandbox policy checks, escalation, tool-context admission, and path resolution.

use super::host;
use crate::common::*;
use crate::suite::sandbox_expect::require_backend;

#[tokio::test]
async fn path_checks_share_the_spawn_policy_rules() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let (w_in, w_out, why, net_ok, net_bad): (bool, bool, String, bool, bool) = eval(
            &h,
            r#"local S = mare.proc.sandbox
               local pol = { level = "workspace-write", network = { allow = { "*.crates.io" } } }
               local a = S.check("write", "sub/new.txt", pol)
               local b, why = S.check("write", "/etc/mare-x", pol)
               return a, b, why, S.check("network", "static.crates.io", pol), S.check("network", "evil.com", pol)"#,
        )
        .await;
        assert!(w_in && !w_out && why.contains("outside the writable roots"), "{why}");
        assert!(net_ok && !net_bad);
        let bare: String = eval(
            &h,
            r#"local ok, e = pcall(mare.proc.sandbox.policy, { network = { allow = { "*" } } }) return tostring(e)"#,
        )
        .await;
        assert!(bare.contains("bare `*`"), "{bare}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn set_current_round_trips_and_validates_extra_roots() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let (removed, level, marker, bad_root): (bool, String, String, String) = eval(
            &h,
            r#"local S = mare.proc.sandbox
               local cur = S.set_current({ level = "workspace-write", network = false })
               local again = S.set_current(S.current())          -- round trip
               assert(again.level == cur.level and #again.roots == #cur.roots)
               local level = S.current().level
               S.set_current(nil)
               local ok, e = pcall(S.set_current, { writable = { "/definitely/missing/dir" } })
               return S.escalate == nil, level, cur.marker, tostring(e)"#,
        )
        .await;
        assert!(removed, "mare.proc.sandbox.escalate must be removed");
        assert_eq!(level, "workspace-write");
        assert_eq!(marker, "[sandbox: file access denied under workspace-write mode]");
        assert!(bad_root.contains("SANDBOX_INVALID_ROOT"), "{bad_root}");
        h.shutdown().await;
    })
    .await
}

/// A tool must not widen its admitted policy through the current or original context.
#[tokio::test]
async fn tool_context_policy_cannot_be_widened_after_admission() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let (current, original, inherited, setter, denials, view_denials): (bool, bool, bool, bool, i64, i64) = eval(
            &h,
            r#"local function run(change, child)
                 local ctx = { cwd = CWD, sandbox = { level = "read-only", network = false } }
                 local ok, set = mare.exec.run(ctx, function()
                     local view = mare.exec.current()
                     local did_set = pcall(mare.proc.sandbox.set_current, "danger-full-access")
                     change(ctx, view)
                     local function attempt() return pcall(mare.fs.write, CWD .. "/escape", "x") end
                     if child then return coroutine.wrap(attempt)(), did_set end
                     return attempt(), did_set
                 end)
                 return ok, set, #(ctx.denials or {})
               end
               local a, setter, da = run(function(_, view) pcall(function() view.sandbox = "danger-full-access" end) end)
               local b, _, db = run(function(ctx) ctx.sandbox.level = "danger-full-access" end)
               local c, _, dc = run(function(ctx) ctx.sandbox.level = "danger-full-access" end, true)
               local visible = mare.exec.run({ cwd = CWD, sandbox = "read-only" }, function()
                   pcall(mare.fs.write, CWD .. "/escape", "x")
                   return #(mare.exec.current().denials or {})
               end)
               return a, b, c, setter, da + db + dc, visible"#,
        ).await;
        assert!(!current && !original && !inherited, "context mutations must never allow a write");
        assert!(!setter, "a tool cannot change the session policy");
        assert_eq!(denials, 3, "the pipeline receives each refusal");
        assert_eq!(view_denials, 1, "the read-only view reports refusals during the call");
        assert!(!env.cwd.join("escape").exists());
        h.shutdown().await;
    }).await
}

/// Raw Seatbelt text cannot replace or silently bypass an admitted tool policy.
#[tokio::test]
async fn a_tool_cannot_supply_an_opaque_seatbelt_profile() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let (restricted, unconfined, narrowed, intersect): (String, String, String, String) = eval(
            &h,
            r#"local function try(base)
                 local ok, err = mare.exec.run({ sandbox = base }, function()
                     return pcall(mare.proc.run, { cmd = "true", sandbox = {
                         profile = "(version 1)(allow default)" } })
                 end)
                 return ok and "ran" or tostring(err)
               end
               local ok, err = mare.exec.run({ sandbox = { profile = "(version 1)(allow default)" } }, function()
                   return pcall(mare.proc.run, { cmd = "true", sandbox = "read-only" })
               end)
               local iok, ierr = pcall(mare.proc.sandbox.intersect, "read-only", { profile = "(version 1)(allow default)" })
               return try("read-only"), try("danger-full-access"), ok and "ran" or tostring(err),
                      iok and "accepted" or tostring(ierr)"#,
        )
        .await;
        assert!(restricted.contains("profile") && restricted.contains("tool"), "{restricted}");
        assert!(unconfined.contains("profile") && unconfined.contains("tool"), "{unconfined}");
        assert!(narrowed.contains("profile") && narrowed.contains("narrow"), "{narrowed}");
        assert!(intersect.contains("opaque") && intersect.contains("intersect"), "{intersect}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_tools_own_policy_combines_per_dimension_with_the_context() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        if !require_backend(
            &h,
            "a_tools_own_policy_combines_per_dimension_with_the_context",
            mare_binding::ossandbox::expect::ANY,
        )
        .await
        {
            return h.shutdown().await;
        }
        let (level, network, disjoint): (String, String, String) = eval(
            &h,
            r#"-- context: workspace writes, network blocked; the tool asks for read-only + open network
               local ctx = { sandbox = { level = "workspace-write", network = false } }
               local r = mare.exec.run(ctx, function()
                   return mare.proc.run({ cmd = "true", sandbox = { level = "read-only", network = true } })
               end)
               local ctx2 = { sandbox = { level = "workspace-write", network = { allow = { "a.example" } } } }
               local r2 = mare.exec.run(ctx2, function()
                   return mare.proc.run({ cmd = "true", sandbox = { level = "workspace-write",
                       network = { allow = { "b.example" } } } })
               end)
               return r.sandbox.level, r.sandbox.network, r2.sandbox.network"#,
        )
        .await;
        assert_eq!(
            (level.as_str(), network.as_str()),
            ("read-only", "blocked"),
            "each dimension takes the stricter side"
        );
        // disjoint host lists: nothing both allow — the network ends up blocked, not refused
        assert_eq!(disjoint, "blocked");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn dangling_symlinks_count_as_outside_the_sandbox() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let out_dir = dunce::canonicalize(outside.path()).unwrap();
        let target = out_dir.join("created-through-link");
        std::os::unix::fs::symlink(&target, env.cwd.join("link")).unwrap();
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        global(&h, "OUT", out_dir.to_string_lossy().to_string());
        let (direct, checked, wrote): (bool, bool, String) = eval(
            &h,
            r#"local pol = { level = "workspace-write", writable = { OUT }, exclude_tmpdir_env_var = true, exclude_slash_tmp = true }
               local d = mare.proc.sandbox.check("write", OUT .. "/direct", pol)
               local c = mare.proc.sandbox.check("write", CWD .. "/link", pol)
               local _, err = mare.exec.run({ cwd = CWD, sandbox = pol }, function()
                   return pcall(mare.fs.write, CWD .. "/link", "x")
               end)
               return d, c, tostring(err)"#,
        )
        .await;
        assert!(direct, "the explicit target parent directory is writable");
        assert!(!checked, "a dangling link inside the workspace is not writable");
        assert!(wrote.contains("denied"), "{wrote}");
        assert!(!target.exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn paths_resolve_like_the_kernel_and_protected_names_hold() {
    // peer batch five items 1, 2, 7, 8: `link/..` follows the link first, a
    // directory swapped for a link between calls is re-resolved, missing .mare is protected,
    // missing .git is not, existing metadata and pointer files are protected, and read-only grants no temp
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let out = dunce::canonicalize(outside.path()).unwrap();
        std::fs::create_dir(out.join("sub")).unwrap();
        std::os::unix::fs::symlink(out.join("sub"), env.cwd.join("link")).unwrap();
        std::fs::create_dir(env.cwd.join("d")).unwrap();
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        global(&h, "OUT", out.to_string_lossy().to_string());
        let r: String = eval(
            &h,
            r#"local pol = { level = "workspace-write", exclude_tmpdir_env_var = true, exclude_slash_tmp = true }
               local function w(p)
                   local ok, err = mare.exec.run({ cwd = CWD, sandbox = pol }, function()
                       return pcall(mare.fs.write, p, "x")
                   end)
                   return ok and "ok" or (tostring(err):find("denied") and "denied" or tostring(err))
               end
               local chk = function(p, po) return tostring(mare.proc.sandbox.check("write", p, po or pol)) end
               local first = w(CWD .. "/d/f.txt")
               os.rename(CWD .. "/d", CWD .. "/d.old")
               mare.proc.run({ cmd = "ln", args = { "-s", OUT, CWD .. "/d" } })
               return table.concat({
                   w(CWD .. "/link/../escape.txt"), first, w(CWD .. "/d/f.txt"),
                   chk(CWD .. "/.mare/config.lua"), chk(CWD .. "/.git/config"),
                   chk((os.getenv("TMPDIR") or "/tmp") .. "/x", { level = "read-only" }),
               }, ",")"#,
        )
        .await;
        assert_eq!(r, "denied,ok,denied,false,true,false", "{r}");
        std::fs::create_dir(env.cwd.join(".mare")).unwrap();
        let existing_mare: bool = eval(
            &h,
            r#"return mare.proc.sandbox.check("write", CWD .. "/.mare/config.lua", { level = "workspace-write" })"#,
        )
        .await;
        assert!(!existing_mare, "an existing .mare remains protected");
        assert!(!out.join("escape.txt").exists() && !out.join("f.txt").exists());
        // a `.git` pointer file (worktree / submodule) and, where the file system folds case, `.GIT`
        std::fs::write(env.cwd.join(".git"), "gitdir: /elsewhere\n").unwrap();
        let (ptr, upper): (bool, bool) = eval(
            &h,
            r#"local pol = { level = "workspace-write", exclude_tmpdir_env_var = true, exclude_slash_tmp = true }
               return mare.proc.sandbox.check("write", CWD .. "/.git", pol),
                   mare.proc.sandbox.check("write", CWD .. "/.GIT/hooks/pre-commit", pol)"#,
        )
        .await;
        assert!(!ptr, ".git pointer file is protected");
        if cfg!(target_os = "macos") {
            assert!(!upper, ".GIT on a case-insensitive volume is .git");
        }
        h.shutdown().await;
    })
    .await
}

/// Issue #770: `ctx:spawn_detached` detaches only `cancel`/`run_cancel` from the triggering tool
/// call so background work outlives call cancellation, while still enforcing frozen sandbox limits,
/// rejecting `lifetime`-scoped contexts, and aborting on plugin unload.
#[tokio::test]
async fn issue_770_spawn_detached_preserves_sandbox_rejects_lifetime_and_aborts_on_unload() {
    local(async {
        let env = TestEnv::new().await;
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let out_file = outside.path().join("escaped.txt");
        let plugin_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("detached_probe.lua"),
            r#"
return {
    name = "detached_probe",
    inject = { "task", "tools" },
    apply = function(ctx)
        mare.g.detach_outlive_done = false
        mare.g.detach_sandbox_blocked = false
        mare.g.detach_write_err = ""
        mare.g.detach_has_sandbox = false
        mare.g.detach_ticks = 0
        mare.g.detach_lifetime_err = ""
        mare.g.detach_err = ""
        ctx.tools:register("probe_detach", {
            description = "probe detached spawn",
            parameters = { type = "object", properties = {} },
            side_effect = "read",
            execute = function()
                ctx:spawn_detached(function()
                    local ok_run, err = pcall(function()
                        local cur = mare.exec.current()
                        local ok_w, w_err = pcall(mare.fs.write, OUT_PATH, "nope")
                        mare.g.detach_sandbox_blocked = not ok_w
                        mare.g.detach_write_err = (not ok_w) and tostring(w_err) or ""
                        mare.g.detach_has_sandbox = cur ~= nil and cur.sandbox ~= nil
                        mare.task.sleep(60)
                        mare.g.detach_outlive_done = true
                    end)
                    if not ok_run then
                        mare.g.detach_err = tostring(err)
                    end
                end)
                return "ok"
            end,
        })
        ctx.tools:register("probe_lifetime_reject", {
            description = "probe lifetime rejection",
            parameters = { type = "object", properties = {} },
            side_effect = "read",
            execute = function()
                local ok, e = pcall(mare.exec.run, { lifetime = "ephemeral-read-only", sandbox = { level = "read-only", network = false } }, function()
                    return ctx:spawn_detached(function() end)
                end)
                mare.g.detach_lifetime_err = (not ok) and tostring(e) or ""
                return "checked"
            end,
        })
        ctx.tools:register("probe_unload_abort", {
            description = "probe unload abort",
            parameters = { type = "object", properties = {} },
            side_effect = "read",
            execute = function()
                ctx:spawn_detached(function()
                    while true do
                        mare.g.detach_ticks = mare.g.detach_ticks + 1
                        if not mare.task.sleep(10) then
                            return
                        end
                    end
                end)
                return "started"
            end,
        })
    end,
}
"#,
        )
        .unwrap();

        let h = env.host().user_plugins().no_session().build().await;
        global(&h, "OUT_PATH", out_file.to_string_lossy().to_string());
        expose(&h);
        let (outlive_done, sandbox_blocked, write_err, has_sandbox, lifetime_err, bg_err): (
            bool,
            bool,
            String,
            bool,
            String,
            String,
        ) = eval(
            &h,
            r#"
            local fg_tok = mare.task.token()
            local r1
            local ok1 = mare.exec.run({ cwd = mare.cwd, sandbox = { level = "workspace-write", network = false }, cancel = fg_tok }, function()
                r1 = T:execute({ id = "d1", name = "probe_detach", arguments = {} }, {})
                return true
            end)
            assert(ok1 and r1 and r1.is_error ~= true, tostring(r1 and r1.content))
            fg_tok:cancel()
            -- Wait past foreground tool completion & cancel: detached task must complete and still stay sandboxed.
            mare.task.sleep(150)
            local r2 = T:execute({ id = "d2", name = "probe_lifetime_reject", arguments = {} }, {})
            assert(r2 and r2.is_error ~= true, tostring(r2 and r2.content))
            local r3 = T:execute({ id = "d3", name = "probe_unload_abort", arguments = {} }, {})
            assert(r3 and r3.is_error ~= true, tostring(r3 and r3.content))
            mare.task.sleep(45)
            return mare.g.detach_outlive_done == true,
                   mare.g.detach_sandbox_blocked == true,
                   tostring(mare.g.detach_write_err or ""),
                   mare.g.detach_has_sandbox == true,
                   tostring(mare.g.detach_lifetime_err or ""),
                   tostring(mare.g.detach_err or "")
            "#,
        )
        .await;
        assert!(crate::common::plugin_active(&h.kernel, "detached_probe"));
        crate::common::unload_plugin(&h.kernel, "detached_probe").await;
        let unload_aborted = !crate::common::plugin_active(&h.kernel, "detached_probe");
        let (ticks_at_unload, ticks_after): (i64, i64) = eval(
            &h,
            "local t0 = mare.g.detach_ticks; mare.task.sleep(60); return t0, mare.g.detach_ticks",
        )
        .await;
        h.shutdown().await;
        assert!(bg_err.is_empty(), "detached task error: {bg_err}");
        assert!(
            outlive_done,
            "ctx:spawn_detached must outlive triggering tool call: sandbox_blocked={sandbox_blocked} write_err={write_err} has_sandbox={has_sandbox} lifetime_err={lifetime_err}"
        );
        assert!(
            sandbox_blocked && has_sandbox && (write_err.contains("sandbox") || write_err.contains("permission") || write_err.contains("denied") || write_err.contains("SANDBOX")),
            "ctx:spawn_detached must preserve frozen sandbox policy: sandbox_blocked={sandbox_blocked} has_sandbox={has_sandbox} write_err={write_err}"
        );
        assert!(!out_file.exists(), "detached task must not escape sandbox write restrictions");
        assert!(
            lifetime_err.contains("EXEC_DETACH_INVALID"),
            "spawn_detached must reject lifetime-scoped exec_ctx: {lifetime_err}"
        );
        assert!(
            unload_aborted && ticks_at_unload >= 1 && ticks_after == ticks_at_unload,
            "plugin unload must abort detached task: unload_aborted={unload_aborted} ticks_at_unload={ticks_at_unload} ticks_after={ticks_after}"
        );
    })
    .await
}
