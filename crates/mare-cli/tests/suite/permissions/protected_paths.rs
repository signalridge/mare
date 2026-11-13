//! Paths that stay protected: git and mare metadata, credentials, missing roots.

use super::*;

#[cfg(target_os = "linux")]
#[tokio::test]
async fn session_gap_preserves_deny_read_acceptance_and_partial_reporting() {
    local(async {
        for accepted in [false, true] {
            let mut env = TestEnv::new().await;
            env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
            std::fs::write(env.cwd.join("secret"), "private").unwrap();
            let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
            global(&h, "ACCEPT_READ", accepted);
            let (content, active): (String, bool) = eval(&h, r#"
              C:on("tool/approval", function(_, _, v)
                return { decision = "allow", grant = "allow_amend", amendment = v.amendment }
              end)
              T:register(C, "bash", { description = "probe", parameters = { type = "object" },
                execute = function() mare.fs.write("combined-marker", "ran"); return "combined ran" end })
              local spec = { level = "workspace-write", network = true, deny_read = { "secret" },
                accept_partial = ACCEPT_READ and { "fs_deny_read" } or {} }
              local ok, r = pcall(T.execute, T, nil, { id = "combined", name = "bash", arguments = { command = "touch combined-marker" } }, { sandbox = spec })
              return tostring(ok and r.content or r), mare.proc.sandbox._gap_has(mare.proc.sandbox.current())
            "#).await;
            if accepted {
                assert!(content.contains("PARTIAL") && content.contains("fs_deny_read"), "{content}");
                assert!(active && env.cwd.join("combined-marker").exists(), "{content}");
            } else {
                assert!(content.contains("fs_deny_read"), "{content}");
                assert!(!active && !env.cwd.join("combined-marker").exists(), "{content}");
            }
            h.shutdown().await;
        }
    }).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn changed_tool_definition_cannot_publish_an_approved_gap() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let (refused, active, ran): (bool, bool, bool) = eval(
            &h,
            r#"
          local ran = false
          local r = T:execute(nil, { id = "definition", name = "bash", arguments = { command = "printf old" } }, {
            approve = function(_, _, v)
              T:register(C, "bash", { description = "replacement", parameters = { type = "object" },
                execute = function() ran = true; return "unexpected" end })
              return { decision = "allow_amend", amendment = v.amendment }
            end,
          })
          return r.refused == true, mare.proc.sandbox._gap_has(mare.proc.sandbox.current()), ran
        "#,
        )
        .await;
        assert!(refused && !active && !ran);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn git_and_mare_metadata_stay_read_only_until_write_git_is_granted() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join(".git/hooks")).unwrap();
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        global(&h, "ROOT", env.cwd.to_string_lossy().to_string());
        let (git, src, mare_dir, granted, why): (bool, bool, bool, bool, String) = eval(
            &h,
            r#"local S, spec = mare.proc.sandbox, { level = "workspace-write" }
               local git, why = S.check("write", ROOT .. "/.git/config", spec)
               return git, S.check("write", ROOT .. "/src/a.txt", spec),
                      S.check("write", ROOT .. "/.mare/init.lua", spec),
                      S.check("write", ROOT .. "/.git/config", { level = "workspace-write", writable = { ROOT .. "/.git" } }),
                      tostring(why)"#,
        )
        .await;
        assert!(!git, ".git is read-only inside the workspace");
        assert!(why.contains("write:.git"), "the denial names the scope to request: {why}");
        assert!(src, "the rest of the workspace stays writable");
        assert!(!mare_dir, "an absent .mare is still protected");
        assert!(granted, "an explicit write:.git grant makes it writable");

        // the kernel profile agrees (Seatbelt / bubblewrap carve-outs), not just the policy layer
        let mech: String = eval(&h, "return mare.proc.sandbox.capabilities().mechanism").await;
        if mech == "seatbelt" || mech == "bwrap" {
            let (blocked, allowed): (i64, i64) = eval(
                &h,
                r#"local a = mare.proc.run({ cmd = "sh", args = { "-c", "echo x > .git/hooks/pre-commit" }, sandbox = { level = "workspace-write", accept_partial = { "fs_protect" } } })
                   local b = mare.proc.run({ cmd = "sh", args = { "-c", "echo x > .git/hooks/pre-commit" },
                                            sandbox = { level = "workspace-write", writable = { ROOT .. "/.git" } } })
                   return a.code, b.code"#,
            )
            .await;
            assert_ne!(blocked, 0, "a sandboxed process can't write git hooks");
            assert_eq!(allowed, 0, "with write:.git it can");
        }
        h.shutdown().await;
    })
    .await
}

/// When the backend cannot protect existing metadata, shell calls need informed approval.
#[tokio::test]
async fn unavailable_protected_path_capability_requires_per_command_approval() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true, "rules": [
            { "argv": ["printf", "ordinary"], "decision": "allow" }
        ] }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let initial: String = eval(&h, r#"return VOTE(BASH("printf ordinary")).decision"#).await;
        assert_eq!(initial, "ask", "an unprotected missing .mare requires approval even in an empty workspace");
        std::fs::create_dir(env.cwd.join(".git")).unwrap();
        let (first, reason, saved, same, other): (String, String, bool, String, String) = eval(&h, r#"
            local c = BASH("printf ordinary")
            local first = VOTE(c)
            local accepted = false
            if type(first.sandbox) == "table" then
              for _, name in ipairs(first.sandbox.accept_partial or {}) do if name == "fs_protect" then accepted = true end end
            end
            C:emit("tool/approval-result", { call = c, decision = "allow_session" })
            return first.decision, tostring(first.reason), accepted,
                   VOTE(BASH("printf ordinary")).decision, VOTE(BASH("printf different")).decision"#).await;
        assert_eq!(first, "ask");
        assert!(reason.contains(".git") && reason.contains(".mare"), "{reason}");
        assert!(saved, "approved execution must explicitly accept the capability gap");
        assert_eq!((same.as_str(), other.as_str()), ("allow", "ask"));
        h.shutdown().await;
    }).await
}

/// Explicitly accepting fs_protect is an informed standing choice, so no extra prompt is needed.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn explicit_protected_path_downgrade_does_not_ask_and_reports_partial() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        std::fs::create_dir(env.cwd.join(".git")).unwrap();
        let h = host(&env, true, json!({ "network": true, "accept_partial": ["fs_protect"], "rules": [
                { "argv": ["git", "push"], "decision": "prompt" }
            ] }),
            json!({ "no_session": true })).await;
        let (content, partial): (String, String) = eval(&h, r#"
            local r = T:execute(nil, { id = "accepted", name = "bash", arguments = { command = "printf ok > accepted.txt" } }, {})
            return tostring(r.content), tostring(r.details and r.details.sandbox and r.details.sandbox.enforcement)"#).await;
        assert_eq!(std::fs::read_to_string(env.cwd.join("accepted.txt")).unwrap(), "ok", "{content}");
        assert_eq!(partial, "partial", "{content}");
        assert!(content.contains("[sandbox: PARTIAL") && content.contains("fs_protect"), "{content}");
        exec(&h, VOTE).await;
        let still_asked: String = eval(&h, r#"return VOTE(BASH("git push")).decision"#).await;
        assert_eq!(still_asked, "ask", "accepting fs_protect must not bypass other approval rules");
        h.shutdown().await;
    }).await
}

/// The Windows backend has no fs_protect; explicit acceptance must preserve other asks.
#[cfg(windows)]
#[tokio::test]
async fn windows_explicit_metadata_gap_is_partial_without_an_extra_prompt() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir(env.cwd.join(".git")).unwrap();
        let h = host(
            &env,
            true,
            json!({ "network": true, "accept_partial": ["fs_protect"], "rules": [
            { "argv": ["git", "push"], "decision": "prompt" }
        ] }),
            json!({ "no_session": true }),
        )
        .await;
        let (content, partial): (String, String) = eval(
            &h,
            r#"
            local r = T:execute(nil, { id = "accepted", name = "powershell", arguments = {
                command = "Set-Content -NoNewline -Path accepted.txt -Value ok" } }, {})
            return tostring(r.content), tostring(r.details and r.details.sandbox and r.details.sandbox.enforcement)"#,
        )
        .await;
        assert_eq!(std::fs::read_to_string(env.cwd.join("accepted.txt")).unwrap(), "ok", "{content}");
        assert_eq!(partial, "partial", "{content}");
        assert!(content.contains("[sandbox: PARTIAL") && content.contains("fs_protect"), "{content}");
        exec(&h, VOTE).await;
        let still_asked: String = eval(&h, r#"return VOTE(BASH("git push")).decision"#).await;
        assert_eq!(still_asked, "ask", "accepting fs_protect must not bypass other approval rules");
        h.shutdown().await;
    })
    .await
}

/// Approval is meaningful only if denial stops the command and approval runs it as PARTIAL.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn approved_metadata_gap_runs_partial_and_denial_never_runs() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        std::fs::create_dir(env.cwd.join(".git")).unwrap();
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let (denied, unavailable, granted, partial, prompt, background, background_partial): (bool, bool, String, String, String, String, String) = eval(&h, r#"
            local function call(id, file, decision)
              local result = T:execute(nil, { id = id, name = "bash", arguments = { command = "printf ok > " .. file } }, {
                approve = function(_, _, verdict) PROMPT = verdict.reason; return { decision = decision } end,
              })
              return result
            end
            local no = call("no", "denied.txt", "deny")
            local none = T:execute(nil, { id = "none", name = "bash", arguments = { command = "printf no > unavailable.txt" } }, {})
            local yes = call("yes", "allowed.txt", "allow")
            local bg = T:execute(nil, { id = "bg", name = "bash", arguments = { command = "sleep 0.1", run_in_background = true } }, {
              approve = function() return { decision = "allow" } end,
            })
            return no.refused == true, none.refused == true, tostring(yes.content), tostring(yes.details and yes.details.sandbox and yes.details.sandbox.enforcement),
                   tostring(PROMPT), tostring(bg.content), tostring(bg.details and bg.details.sandbox and bg.details.sandbox.enforcement)"#).await;
        assert!(denied && !env.cwd.join("denied.txt").exists());
        assert!(unavailable && !env.cwd.join("unavailable.txt").exists(), "headless calls must not silently run");
        assert_eq!(std::fs::read_to_string(env.cwd.join("allowed.txt")).unwrap(), "ok", "{granted}");
        assert_eq!(partial, "partial", "{granted}");
        assert!(granted.contains("[sandbox: PARTIAL") && granted.contains("fs_protect"), "{granted}");
        assert!(prompt.contains(".git") && prompt.contains(".mare"), "{prompt}");
        assert_eq!(background_partial, "partial", "{background}");
        assert!(background.contains("[sandbox: PARTIAL") && background.contains("fs_protect"), "{background}");
        h.shutdown().await;
    }).await
}

/// A filesystem that cannot host the synthetic mount is an approval gap, not a silent failure.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_uncreatable_mount_point_requires_approval_and_reports_partial() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let mechanism: String = eval(&h, "return mare.proc.sandbox.capabilities().mechanism").await;
        if mechanism != "bwrap" { return h.shutdown().await; }
        exec(&h, VOTE).await;
        let (decision, partial, prompt, content): (String, String, String, String) = eval(&h, r#"
            mare.proc.sandbox.set_current({ level = "workspace-write", cwd = "/sys", network = true })
            local v = VOTE(BASH("pwd"))
            local result = T:execute(nil, { id = "fs-gap", name = "bash", arguments = { command = "pwd" } }, {
              approve = function(_, _, verdict) PROMPT = verdict.reason; return { decision = "allow" } end,
            })
            return v.decision, tostring(result.details and result.details.sandbox and result.details.sandbox.enforcement), tostring(PROMPT), tostring(result.content)"#).await;
        assert_eq!(decision, "ask");
        assert_eq!(partial, "partial", "{content}");
        assert!(content.contains("[sandbox: PARTIAL") && content.contains("fs_protect"), "{content}");
        assert!(prompt.contains(".mare"), "{prompt}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn write_git_in_a_worktree_grants_the_gitdir_it_points_to() {
    local(async {
        let env = TestEnv::new().await;
        // a worktree: `.git` is a pointer file to a gitdir (here inside the workspace)
        std::fs::create_dir_all(env.cwd.join(".gitstore/wt")).unwrap();
        std::fs::write(env.cwd.join(".git"), "gitdir: .gitstore/wt\n").unwrap();
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        global(&h, "ROOT", env.cwd.to_string_lossy().to_string());
        exec(&h, VOTE).await;
        let (protected, scope_dir): (bool, String) = eval(
            &h,
            r#"local ok = mare.proc.sandbox.check("write", ROOT .. "/.gitstore/wt/HEAD", { level = "workspace-write" })
               local v = VOTE(BASH("git commit -m x", "write:.git", "commit the change"))
               local w = type(v.sandbox) == "table" and (v.sandbox.writable or v.sandbox.write) or {}
               return ok, tostring(w[#w])"#,
        )
        .await;
        assert!(!protected, "the gitdir a worktree points to is protected too");
        assert!(
            std::path::Path::new(&scope_dir).ends_with(".gitstore/wt"),
            "write:.git grants the gitdir: {scope_dir}"
        );
        h.shutdown().await;
    })
    .await
}

/// Unix only: the check reads POSIX mode bits (`st.mode & 0o077`, llm/auth_store.lua); Windows
/// files carry ACLs, not mode bits, so there is nothing for this check to read there.
#[cfg(unix)]
#[tokio::test]
async fn credential_files_readable_by_others_are_refused() {
    local(async {
        use std::os::unix::fs::PermissionsExt;
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        global(&h, "L", h.service_table("llm").unwrap());
        let auth: String = eval(&h, "return mare.paths.auth").await;
        let auth = std::path::PathBuf::from(auth);
        std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
        std::fs::write(&auth, r#"{"openai": {"key": "sk-test"}}"#).unwrap();
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (ok, err): (bool, String) =
            eval(&h, r#"local ok, e = pcall(L.auth_get, L, nil, "openai") return ok, tostring(e)"#).await;
        assert!(!ok && err.contains("readable by other users") && err.contains("mare doctor --fix"), "{err}");
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o600)).unwrap();
        let ok: bool = eval(&h, r#"return L:auth_get(nil, "openai") ~= nil"#).await;
        assert!(ok, "0600 is fine");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_missing_writable_root_is_reported_once_by_name() {
    local(async {
        let env = TestEnv::new().await;
        let present = env.cwd.join("present");
        std::fs::create_dir(&present).unwrap();
        let missing = env.cwd.join("not-there");
        let b = env.host().config(json!({
            "plugins": { "permissions": { "enabled": true, "writable": [present, missing] } }
        }));
        let mut opts = b.opts;
        opts.mode = Mode::Tui;
        let ui = mare_shared::ui::UiShared::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *ui.tx.write().unwrap() = Some(tx);
        let h = mare_host::Host::with_ui(opts, ui).await.unwrap();
        expose(&h);
        global(&h, "P", h.service_table("permissions").unwrap());
        // the notice waits for the first frame; a preset switch re-reads the roots without repeating it
        exec(&h, r#"C:emit("app/ready", {})"#).await;
        exec(&h, r#"P:set(nil, "read-only"); P:set(nil, "auto")"#).await;
        let mut notices = vec![];
        while let Ok(cmd) = rx.try_recv() {
            if let mare_shared::ui::UiCmd::Notify { text, level } = cmd
                && text.contains("Writable root")
            {
                notices.push((text, level));
            }
        }
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].0.contains(missing.to_str().unwrap()), "{notices:?}");
        assert!(!notices[0].0.contains("present"), "{notices:?}");
        assert_eq!(notices[0].1, "warning");
        let roots: Vec<String> = eval(&h, "return mare.proc.sandbox.current().roots").await;
        assert!(roots.iter().any(|r| r.ends_with("present")), "{roots:?}");
        assert!(!roots.iter().any(|r| r.ends_with("not-there")), "{roots:?}");
        h.shutdown().await;
    })
    .await
}

/// Real bubblewrap asks neither for an empty workspace nor for existing metadata.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn bubblewrap_existing_metadata_does_not_add_an_approval() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env, true, json!({ "network": true, "rules": [
            { "argv": ["printf", "ordinary"], "decision": "allow" }
        ] }), json!({ "no_session": true })).await;
        let mechanism: String = eval(&h, "return mare.proc.sandbox.capabilities().mechanism").await;
        if mechanism != "bwrap" { return h.shutdown().await; }
        exec(&h, VOTE).await;
        let empty: String = eval(&h, r#"return VOTE(BASH("printf ordinary")).decision"#).await;
        assert_eq!(empty, "allow");
        std::fs::create_dir(env.cwd.join(".git")).unwrap();
        let (vote, calls, enforcement): (String, i64, String) = eval(&h, r#"
            local vote = VOTE(BASH("printf ordinary")).decision
            local calls = 0
            local result = T:execute(nil, { id = "s7-existing", name = "bash", arguments = { command = "printf ordinary" } }, {
                approve = function() calls = calls + 1; return { decision = "deny" } end,
            })
            return vote, calls, tostring(result.details and result.details.sandbox and result.details.sandbox.enforcement)
        "#).await;
        assert_eq!(vote, "allow");
        assert_eq!(calls, 0);
        assert_eq!(enforcement, "full");
        h.shutdown().await;
    }).await
}

#[cfg(target_os = "linux")]
struct CrashSandboxCleanup(std::path::PathBuf);

#[cfg(target_os = "linux")]
impl Drop for CrashSandboxCleanup {
    fn drop(&mut self) {
        use std::os::unix::ffi::OsStrExt;
        let Ok(entries) = std::fs::read_dir("/proc") else { return };
        let root = self.0.as_os_str().as_bytes();
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else { continue };
            let Ok(args) = std::fs::read(entry.path().join("cmdline")) else { continue };
            let mut args = args.split(|b| *b == 0);
            if args.next() == Some(b"bwrap".as_slice()) && args.any(|arg| arg == root) {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

/// An abandoned synthetic target is diagnosed and retained until deliberate recovery.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn abandoned_target_asks_with_recovery_diagnostic() {
    local(async {
        let mut env = TestEnv::new().await;
        let workspace = tempfile::Builder::new().prefix("mare-s7-orphan-test-").tempdir().unwrap();
        env.cwd = dunce::canonicalize(workspace.path()).unwrap();
        let _cleanup = CrashSandboxCleanup(env.cwd.clone());
        let usable = std::process::Command::new("bwrap")
            .args([
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--unshare-pid",
                "--proc",
                "/proc",
                "--die-with-parent",
                "--",
                "true",
            ])
            .status()
            .is_ok_and(|s| s.success());
        if !usable {
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "suite::sandbox::separate_hosts_keep_concurrent_sandboxes_protected", "--nocapture"])
            .env("MARE_S7_SHARED_WORKSPACE", &env.cwd)
            .env("MARE_S7_HOST_LABEL", "crash")
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(env.cwd.join(".mare").is_dir());
        let h = host(
            &env,
            true,
            json!({ "network": true, "rules": [
            { "argv": ["printf", "ordinary"], "decision": "allow" }
        ] }),
            json!({ "no_session": true }),
        )
        .await;
        exec(&h, VOTE).await;
        let (decision, reason, enforcement, unavailable): (String, String, String, bool) = eval(&h, r#"
            local policy = mare.proc.sandbox.policy({level = "workspace-write", network = true})
            local unavailable = false
            for _, cap in ipairs(policy.unavailable or {}) do if cap == "fs_protect" then unavailable = true end end
            local v = VOTE(BASH("printf ordinary"))
            local result = T:execute(nil, { id = "orphan", name = "bash", arguments = { command = "printf ordinary" } }, {
                approve = function() return { decision = "allow" } end,
            })
            return v.decision, tostring(v.reason), tostring(result.details and result.details.sandbox and result.details.sandbox.enforcement), unavailable
        "#).await;
        assert_eq!(decision, "ask");
        assert!(unavailable, "status must report the abandoned-target gap");
        assert_eq!(enforcement, "partial");
        assert!(
            reason.contains("unexpected shutdown") && reason.contains("confirm no sandbox processes remain"),
            "{reason}"
        );
        assert!(env.cwd.join(".mare").is_dir(), "the target remains until deliberate recovery");
        h.shutdown().await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    })
    .await
}

/// Session gap acceptance applies to the root and backend, never to other rules or sessions.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn session_gap_acceptance_is_scoped_and_stays_partial() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(
            &env,
            true,
            json!({ "network": true, "rules": [
            { "argv": ["git", "push"], "decision": "prompt" },
            { "argv": ["rm", "-rf"], "decision": "forbidden" }
        ] }),
            json!({ "no_session": true }),
        )
        .await;
        exec(&h, VOTE).await;
        let (first, later, ask, deny, partial, reset, resumed): (
            String,
            String,
            String,
            String,
            String,
            String,
            String,
        ) = eval(
            &h,
            r#"
            local r = T:execute(nil, { id = "gap", name = "bash", arguments = { command = "printf one" } }, {
              approve = function(_, _, verdict)
                assert(verdict.amendment.kind == "fs_protect_session")
                return { decision = "allow_amend", amendment = verdict.amendment }
              end,
            })
            local later = VOTE(BASH("printf two")).decision
            local ask = VOTE(BASH("git push")).decision
            local deny = VOTE(BASH("rm -rf danger")).decision
            local partial = tostring(r.details and r.details.sandbox and r.details.sandbox.enforcement)
            C:emit("session/new", {})
            local reset = VOTE(BASH("printf three")).decision
            C:emit("session/loaded", {})
            return tostring(r.content), later, ask, deny, partial, reset, VOTE(BASH("printf four")).decision
        "#,
        )
        .await;
        assert!(first.contains("[sandbox: PARTIAL"), "{first}");
        assert_eq!(
            (later.as_str(), ask.as_str(), deny.as_str(), partial.as_str(), reset.as_str(), resumed.as_str()),
            ("allow", "ask", "deny", "partial", "ask", "ask")
        );
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn invalidated_gap_approval_is_not_remembered() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (refused, prompts, next): (bool, i64, String) = eval(
            &h,
            r#"
            local prompts = 0
            local r = T:execute(nil, { id = "invalid", name = "bash", arguments = { command = "printf one" } }, {
              approve = function(call, _, verdict)
                prompts = prompts + 1
                if prompts == 1 then
                  call.arguments.command = "printf changed"
                  return { decision = "allow_amend", amendment = verdict.amendment }
                end
                return { decision = "deny" }
              end,
            })
            return r.refused == true, prompts, VOTE(BASH("printf later")).decision
        "#,
        )
        .await;
        assert!(refused);
        assert_eq!(prompts, 2);
        assert_eq!(next, "ask");
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn concurrent_gap_requests_recheck_after_acceptance() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let (prompts, a, b): (i64, String, String) = eval(&h, r#"
            local release, wait = mare.task.channel()
            local prompts = 0
            local function approve(_, _, verdict)
              prompts = prompts + 1
              if prompts == 1 then wait:recv() end
              return { decision = "allow_amend", amendment = verdict.amendment }
            end
            local function run(id)
              return T:execute(nil, { id = id, name = "bash", arguments = { command = "printf " .. id } }, { approve = approve })
            end
            local one = mare.task.spawn(function() return run("one") end)
            while prompts == 0 do mare.task.sleep(5) end
            local two = mare.task.spawn(function() return run("two") end)
            mare.task.sleep(20)
            release:send(true)
            local a, b = one:wait(), two:wait()
            return prompts, tostring(a.content), tostring(b.content)
        "#).await;
        assert_eq!(prompts, 1);
        assert!(a.contains("[sandbox: PARTIAL"), "{a}");
        assert!(b.contains("[sandbox: PARTIAL"), "{b}");
        h.shutdown().await;
    }).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn session_gap_is_bound_to_backend_and_writable_roots() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        std::fs::create_dir(env.cwd.join("other")).unwrap();
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        global(&h, "ROOT", env.cwd.to_string_lossy().to_string());
        exec(&h, VOTE).await;
        let (same, other_backend, other_root, back): (String, String, String, String) = eval(
            &h,
            r#"
            T:execute(nil, { id = "yes", name = "bash", arguments = { command = "printf yes" } }, {
              approve = function(_, _, v) return { decision = "allow_amend", amendment = v.amendment } end,
            })
            local same = VOTE(BASH("printf one")).decision
            local caps = mare.proc.sandbox.capabilities
            mare.proc.sandbox.capabilities = function(...)
              local c = caps(...); c.mechanism = "different-backend"; return c
            end
            local other_backend = VOTE(BASH("printf two")).decision
            mare.proc.sandbox.capabilities = caps
            mare.proc.sandbox.set_current({ level = "workspace-write", cwd = ROOT .. "/other", network = true })
            local other_root = VOTE(BASH("printf three")).decision
            mare.proc.sandbox.set_current({ level = "workspace-write", cwd = ROOT, network = true })
            return same, other_backend, other_root, VOTE(BASH("printf four")).decision
        "#,
        )
        .await;
        assert_eq!(
            (same.as_str(), other_backend.as_str(), other_root.as_str(), back.as_str()),
            // Lua can shadow the display capability function, but cannot change the host backend.
            ("allow", "allow", "ask", "ask")
        );
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn reloading_permissions_revokes_host_gap_approval() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (before, after, active): (String, String, bool) = eval(
            &h,
            r#"
            T:execute(nil, { id = "before-reload", name = "bash", arguments = { command = "printf before" } }, {
              approve = function(_, _, v) return { decision = "allow_amend", amendment = v.amendment } end,
            })
            local before = VOTE(BASH("printf next")).decision
            C:reload("permissions")
            return before, VOTE(BASH("printf after")).decision,
              mare.proc.sandbox._gap_has(mare.proc.sandbox.current())
        "#,
        )
        .await;
        assert_eq!((before.as_str(), after.as_str()), ("allow", "ask"));
        assert!(!active);
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn child_does_not_inherit_parent_gap_acceptance() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(
            &env,
            true,
            json!({ "network": true, "rules": [
            { "argv": ["printf"], "decision": "allow" }
        ] }),
            json!({ "no_session": true }),
        )
        .await;
        let (parent, asked, child): (String, i64, String) = eval(
            &h,
            r#"
            local parent = T:execute(nil, { id = "parent", name = "bash", arguments = { command = "printf parent" } }, {
              approve = function(_, _, v) return { decision = "allow_amend", amendment = v.amendment } end,
            })
            local asked = 0
            C:on("tool/approval", function(call)
              if call.origin then asked = asked + 1 end
              return { decision = "deny" }
            end)
            local script = {
              { tool_calls = { { name = "bash", arguments = { command = "printf child" } } } },
              { text = "done" },
            }
            local agent = mare.agent.spawn({ prompt = "child", no_session = true,
              config = { model = "faux/echo", plugins = { ["provider-faux"] = { script_json = mare.json.encode(script) } } } })
            local result = agent:wait()
            return tostring(parent.content), asked, mare.json.encode(result.messages)
        "#,
        )
        .await;
        assert!(parent.contains("[sandbox: PARTIAL"), "{parent}");
        assert_eq!(asked, 1, "child must ask despite parent acceptance and matching allow rule: {child}");
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn child_can_accept_its_own_gap_without_sharing_it() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let (asked, result): (i64, String) = eval(
            &h,
            r#"
            local asked = 0
            C:on("tool/approval", function(call, _, v)
              if call.origin then asked = asked + 1 end
              return { decision = "allow", grant = "allow_amend", amendment = v.amendment }
            end)
            local script = {
              { tool_calls = {
                { name = "bash", arguments = { command = "printf one" } },
                { name = "bash", arguments = { command = "printf two" } },
              } },
              { text = "done" },
            }
            local function run()
              local agent = mare.agent.spawn({ prompt = "child", no_session = true,
                config = { model = "faux/echo", plugins = { ["provider-faux"] = { script_json = mare.json.encode(script) } } } })
              return mare.json.encode(agent:wait().messages)
            end
            local one, two = run(), run()
            return asked, one .. two
        "#,
        )
        .await;
        assert_eq!(asked, 2, "{result}");
        assert_eq!(result.matches("[sandbox: PARTIAL").count(), 4, "{result}");
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancelled_gap_approval_does_not_block_later_approvals() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let (cancelled, completed, denied): (bool, bool, bool) = eval(
            &h,
            r#"
            local completed = mare.task.timeout(80, function()
              return T:execute(nil, { id = "stalled", name = "bash", arguments = { command = "printf one" } }, {
                approve = function(_, _, v) return { decision = "allow_amend", amendment = v.amendment } end,
                on_state = function(_, state) if state == "started" then mare.task.sleep(10000) end; return true end,
              })
            end)
            local done, result = mare.task.timeout(500, function()
              return T:execute(nil, { id = "later", name = "bash", arguments = { command = "printf two" } }, {
                approve = function() return { decision = "deny" } end,
              })
            end)
            return not completed, done, done and result.refused == true
        "#,
        )
        .await;
        assert!(cancelled && completed && denied);
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn outer_select_cancellation_discards_gap_before_reusing_call_id() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (winner, prompts, refused, next): (i64, i64, bool, String) = eval(&h, r#"
            local reached_tx, reached_rx = mare.task.channel()
            local hold_tx, hold_rx = mare.task.channel()
            local prompts = 0
            local function call() return { id = "reuse", name = "bash", arguments = { command = "touch gap-cancel-marker" } } end
            local winner = mare.task.select(
              function()
                return T:execute(nil, call(), {
                  approve = function(_, _, v)
                    prompts = prompts + 1
                    return { decision = "allow_amend", amendment = v.amendment }
                  end,
                  on_state = function(_, state)
                    if state == "started" then reached_tx:send(true); hold_rx:recv() end
                    return true
                  end,
                })
              end,
              function() reached_rx:recv(); return "cancel the execution branch" end)
            hold_tx:send(true)
            local result = T:execute(nil, call(), {
              approve = function() prompts = prompts + 1; return { decision = "deny" } end,
            })
            return winner, prompts, result.refused == true, VOTE(BASH("printf later")).decision
        "#).await;
        assert_eq!(winner, 2);
        assert_eq!(prompts, 2);
        assert!(refused);
        assert_eq!(next, "ask");
        assert!(!env.cwd.join("gap-cancel-marker").exists());
        h.shutdown().await;
    }).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn failed_started_record_discards_gap_before_reusing_call_id() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let (failed, denied, prompts, active): (String, bool, i64, bool) = eval(&h, r#"
            local prompts = 0
            local function call() return { id = "reuse", name = "bash", arguments = { command = "touch gap-persist-marker" } } end
            local first = T:execute(nil, call(), {
              approve = function(_, _, v) prompts = prompts + 1; return { decision = "allow_amend", amendment = v.amendment } end,
              on_state = function(_, state) if state == "started" then return false, "injected failure" end; return true end,
            })
            local next = T:execute(nil, call(), { approve = function() prompts = prompts + 1; return { decision = "deny" } end })
            return tostring(first.error_code), next.refused == true, prompts,
              mare.proc.sandbox._gap_has(mare.proc.sandbox.current())
        "#).await;
        assert_eq!(failed, "persist_failed");
        assert!(denied && prompts == 2 && !active);
        assert!(!env.cwd.join("gap-persist-marker").exists());
        h.shutdown().await;
    }).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn gap_ticket_rejects_failed_yielding_and_reentrant_validation() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": false }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (result, active, next): (String, bool, String) = eval(
            &h,
            r#"
            local policy = mare.proc.sandbox.current()
            policy.accept_partial = { "fs_protect" }
            local service = C:service("permissions"); local validator = service._validate_gap
            local outcomes = {}
            for _, mode in ipairs({ "false", "error", "yield", "reenter", "reenter-other", "reenter-forged" }) do
              local ticket = assert(mare.proc.sandbox._gap_prepare(mode, "key", "snapshot", policy, policy, service, validator, mare.cwd))
              local other = assert(mare.proc.sandbox._gap_prepare(mode, "key", "snapshot", policy, policy, service, validator, mare.cwd))
              local ctx = { call_id = mode, approval_key = "key", approval_snapshot = "snapshot",
                sandbox = policy, __mare_gap_ticket = ticket }
              local ok, value, before, replay, nested = mare.exec.run(ctx, function()
                local before = mare.exec.current().sandbox.accept_partial or {}
                local nested = false
                local ok, value = pcall(mare.exec._commit_gap, ticket, service, validator, function()
                  if mode == "error" then error("validation failed") end
                  if mode == "yield" then coroutine.yield() end
                  if mode == "reenter" then
                    nested = mare.exec._commit_gap(ticket, service, validator, function() return true end)
                    return true -- a faulty validator must not erase the reentrancy violation
                  end
                  if mode == "reenter-other" then
                    nested = mare.exec._commit_gap(other, service, validator, function() return true end)
                    return true
                  end
                  if mode == "reenter-forged" then
                    nested = mare.exec._commit_gap({}, service, validator, function() return true end)
                    return true
                  end
                  return false
                end)
                return ok, value, #before, mare.exec._commit_gap(ticket, service, validator, function() return true end), nested
              end)
              outcomes[#outcomes + 1] = table.concat({ mode, tostring(ok), tostring(value), tostring(before),
                tostring(replay), tostring(nested) }, ":")
            end
            return table.concat(outcomes, ";"), mare.proc.sandbox._gap_has(policy), VOTE(BASH("printf later")).decision
        "#,
        )
        .await;
        assert!(result.contains("false:true:false:0:false:false"), "{result}");
        assert!(result.contains("error:true:false:0:false:false"), "{result}");
        assert!(result.contains("yield:true:false:0:false:false"), "{result}");
        assert!(result.contains("reenter:true:false:0:false:false"), "{result}");
        assert!(result.contains("reenter-other:true:false:0:false:false"), "{result}");
        assert!(result.contains("reenter-forged:true:false:0:false:false"), "{result}");
        assert_eq!(result.matches(":0:false:false").count(), 6, "{result}");
        assert!(!active, "{result}");
        assert_eq!(next, "ask");
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn gap_ticket_cannot_be_minted_in_tool_context_or_substituted() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let (minted, swapped, forged, active): (bool, bool, bool, bool) = eval(
            &h,
            r#"
            local p = mare.proc.sandbox.current(); p.accept_partial = { "fs_protect" }
            local service = C:service("permissions"); local validator = service._validate_gap
            local one = assert(mare.proc.sandbox._gap_prepare("id", "key", "snapshot", p, p, service, validator, mare.cwd))
            local other = assert(mare.proc.sandbox._gap_prepare("id", "key", "snapshot", p, p, service, validator, mare.cwd))
            local minted, swapped, forged = mare.exec.run({ call_id = "id", approval_key = "key",
              approval_snapshot = "snapshot", sandbox = p, __mare_gap_ticket = one }, function()
                local minted = mare.proc.sandbox._gap_prepare("id", "key", "snapshot", p, p, service, validator, mare.cwd) ~= nil
                local swapped = mare.exec._commit_gap(other, service, validator, function() return true end)
                local ok, result = pcall(mare.exec._commit_gap, {}, service, validator, function() return true end)
                return minted, swapped, ok and result == true
            end)
            return minted, swapped, forged, mare.proc.sandbox._gap_has(p)
        "#,
        )
        .await;
        assert!(!minted && !swapped && !forged && !active);
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn replacement_permissions_failure_leaves_no_gap_or_reusable_approval() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let (outcomes, active): (String, bool) = eval(&h, r#"
            local original = C:service("permissions")
            local results = {}
            for _, mode in ipairs({ "false", "error", "yield", "true", "mutate" }) do
              local replacement = {}
              for k, v in pairs(original) do replacement[k] = v end
              local saved_validator = original._validate_gap
              replacement._validate_gap = function()
                if mode == "error" then error("service failure") end
                if mode == "yield" then coroutine.yield() end
                if mode == "true" or mode == "mutate" then return true end
                return false
              end
              local prompts = 0
              local function call() return { id = "same-id", name = "bash", arguments = { command = "touch gap-replacement-marker" } } end
              local first = T:execute(nil, call(), {
                approve = function(_, _, v) prompts = prompts + 1; return { decision = "allow_amend", amendment = v.amendment } end,
                on_state = function(_, state)
                  if state == "started" then
                    if mode == "mutate" then original._validate_gap = replacement._validate_gap
                    else C:provide("permissions", replacement) end
                  end
                  return true
                end,
              })
              original._validate_gap = saved_validator
              C:provide("permissions", original)
              local retry = T:execute(nil, call(), { approve = function() prompts = prompts + 1; return { decision = "deny" } end })
              results[#results + 1] = table.concat({ mode, tostring(first.is_error), tostring(retry.refused), prompts }, ":")
            end
            return table.concat(results, ";"), mare.proc.sandbox._gap_has(mare.proc.sandbox.current())
        "#).await;
        assert_eq!(outcomes, "false:true:true:2;error:true:true:2;yield:true:true:2;true:true:true:2;mutate:true:true:2");
        assert!(!active);
        assert!(!env.cwd.join("gap-replacement-marker").exists());
        h.shutdown().await;
    }).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn gap_notification_failure_before_execution_does_not_publish() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (ok, active, next): (bool, bool, String) = eval(&h, r#"
            local spawn = mare.task.spawn
            local ok = pcall(function()
              T:execute(nil, { id = "notify-fail", name = "bash", arguments = { command = "touch gap-notify-marker" } }, {
                approve = function(_, _, v) return { decision = "allow_amend", amendment = v.amendment } end,
                on_state = function(_, state)
                  if state == "started" then mare.task.spawn = function() error("injected spawn failure") end end
                  return true
                end,
              })
            end)
            mare.task.spawn = spawn
            return ok, mare.proc.sandbox._gap_has(mare.proc.sandbox.current()), VOTE(BASH("printf later")).decision
        "#).await;
        assert!(!ok);
        assert!(!active);
        assert_eq!(next, "ask");
        assert!(!env.cwd.join("gap-notify-marker").exists());
        h.shutdown().await;
    }).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn child_outer_select_cancellation_cannot_reuse_parent_gap_approval() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let plugin_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("gap-cancel-probe.lua"), r#"
          return { name = "gap-cancel-probe", inject = { "tools" }, apply = function(ctx)
            if mare.mode ~= "child" then return end
            local key
            ctx:on("tool/approval-result", function(ev) key = ev.call.approval_key end)
            ctx:on("agent/start", function()
              local tools = ctx:inject("tools")
              local reached_tx, reached_rx = mare.task.channel()
              local hold_tx, hold_rx = mare.task.channel()
              local function call() return { id = "same-child-id", name = "bash", arguments = { command = "touch child-gap-cancel-marker" } } end
              local winner = mare.task.select(
                function() return tools:execute(call(), { on_state = function(_, state)
                  if state == "started" then reached_tx:send(true); hold_rx:recv() end
                  return true
                end }) end,
                function() return mare.task.timeout(2000, function() return reached_rx:recv() end) end)
              hold_tx:send(true)
              local retry = tools:execute(call(), {})
              local failed = tools:execute(call(), { on_state = function(_, state)
                if state == "started" then return false, "injected failure" end
                return true
              end })
              local after_failure = tools:execute(call(), {})
              local changed = tools:execute(call(), { on_state = function(_, state)
                if state == "started" then
                  ctx:emit("probe/parent-policy-barrier", {})
                  for _ = 1, 200 do
                    if mare.fs.stat("parent-policy-ready") then break end
                    mare.task.sleep(10)
                  end
                end
                return true
              end })
              local after_change = tools:execute(call(), {})
              local policy = mare.proc.sandbox.current()
              policy.accept_partial = { "fs_protect" }
              local lifted = mare.exec.run({ call_id = "same-child-id", approval_key = key, sandbox = policy }, function()
                local caps = mare.exec.current().sandbox.accept_partial or {}
                for _, cap in ipairs(caps) do if cap == "fs_protect" then return true end end
                return false
              end)
              ctx:emit("probe/gap-cancel", { winner = winner, refused = retry.refused == true,
                active = mare.proc.sandbox._gap_has(policy), lifted = lifted,
                failed = failed.error_code, failure_refused = after_failure.refused == true,
                changed = changed.refused == true, change_refused = after_change.refused == true })
            end)
          end }
        "#).unwrap();
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let (asked, result): (i64, String) = eval(&h, r#"
          local asked = 0
          C:on("tool/approval", function(_, _, v)
            asked = asked + 1
            if asked == 1 or asked == 3 or asked == 5 then return { decision = "allow", grant = "allow_amend", amendment = v.amendment } end
            return { decision = "deny" }
          end)
          local a = mare.agent.spawn({ prompt = "child", no_session = true,
            config = { model = "faux/echo", plugins = { ["provider-faux"] = { script_json = mare.json.encode({ { text = "done" } }) } } } })
          local seen, events = nil, {}
          local finished = mare.task.timeout(5000, function()
            while true do
              local ev = a:next_event()
              if not ev then break end
              events[#events + 1] = ev.name == "kernel/error" and mare.json.encode(ev.payload) or ev.name
              if ev.name == "probe/parent-policy-barrier" then
                P:add_rules(C, { { argv = { "touch" }, decision = "forbidden" } })
                mare.fs.write("parent-policy-ready", "ready")
              end
              if ev.name == "probe/gap-cancel" then seen = ev.payload; break end
            end
          end)
          if not finished then a:cancel() end
          mare.task.timeout(2000, function() return a:wait() end)
          return asked, mare.json.encode(seen or { events = events, timed_out = not finished })
        "#).await;
        assert_eq!(asked, 5, "{result}");
        assert_eq!(serde_json::from_str::<Value>(&result).unwrap(), json!({"winner":2,"refused":true,"active":false,"lifted":false,"failed":"persist_failed","failure_refused":true,"changed":true,"change_refused":true}));
        assert!(!env.cwd.join("child-gap-cancel-marker").exists());
        h.shutdown().await;
    }).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn reused_child_gap_is_revoked_before_execution_when_parent_tightens() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("gap-reuse-probe.lua"), r#"
          return { name = "gap-reuse-probe", inject = { "tools", "permissions" }, apply = function(ctx)
            if mare.mode ~= "child" then return end
            ctx:on("agent/start", function()
              local tools = ctx:inject("tools")
              local first = tools:execute({ id = "first", name = "bash", arguments = { command = "printf first" } }, {})
              local service = ctx:service("permissions")
              local original = service._gap_revision
              local armed, checks = false, 0
              service._gap_revision = function(...)
                local revision = original(...)
                if armed then
                  checks = checks + 1
                  if checks == 2 then
                    ctx:emit("probe/reuse-barrier", {})
                    for _ = 1, 200 do
                      if mare.fs.stat("reuse-parent-ready") then break end
                      mare.task.sleep(10)
                    end
                  end
                end
                return revision
              end
              local second = tools:execute({ id = "second", name = "bash", arguments = { command = "touch gap-reuse-marker" } }, {
                on_state = function(_, state) if state == "started" then armed = true end; return true end,
              })
              service._gap_revision = original
              ctx:emit("probe/reuse-result", { first = first.is_error ~= true, refused = second.refused == true,
                active = mare.proc.sandbox._gap_has(mare.proc.sandbox.current()), checks = checks })
            end)
          end }
        "#).unwrap();
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let (asked, result): (i64, String) = eval(&h, r#"
          local asked = 0
          C:on("tool/approval", function(_, _, v)
            asked = asked + 1
            return { decision = "allow", grant = "allow_amend", amendment = v.amendment }
          end)
          local a = mare.agent.spawn({ prompt = "child", no_session = true,
            config = { model = "faux/echo", plugins = { ["provider-faux"] = { script_json = mare.json.encode({ { text = "done" } }) } } } })
          local seen, events = nil, {}
          local finished = mare.task.timeout(5000, function()
            while true do
              local ev = a:next_event(); if not ev then break end
              events[#events + 1] = ev.name == "kernel/error" and mare.json.encode(ev.payload) or ev.name
              if ev.name == "probe/reuse-barrier" then
                P:add_rules(C, { { argv = { "touch" }, decision = "forbidden" } })
                mare.fs.write("reuse-parent-ready", "ready")
              end
              if ev.name == "probe/reuse-result" then seen = ev.payload; break end
            end
          end)
          if not finished then a:cancel() end
          mare.task.timeout(2000, function() return a:wait() end)
          return asked, mare.json.encode(seen or { events = events, timed_out = not finished })
        "#).await;
        assert_eq!(asked, 1, "{result}");
        let result: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(result["first"], true, "{result}");
        assert_eq!(result["refused"], true, "{result}");
        assert_eq!(result["active"], false, "{result}");
        assert!(!env.cwd.join("gap-reuse-marker").exists(), "{result}");
        h.shutdown().await;
    }).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn gap_dialog_explains_the_choice_and_never_persists_a_rule() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (title, item, content, next, rules): (String, String, String, String, i64) = eval(
            &h,
            r#"
            local title, label
            mare.ui.connected = function() return true end
            mare.ui.select = function(o)
              title = o.title
              for i, item in ipairs(o.items) do
                local text = type(item) == "table" and item.label or item
                if text:find("protection gap for this session", 1, true) then label = text; return i end
              end
              return nil
            end
            local r = T:execute(nil, { id = "ui", name = "bash", arguments = { command = "printf ok" } }, {})
            return tostring(title), tostring(label), tostring(r.content), VOTE(BASH("printf another")).decision,
                   #(P:rules() or {})
        "#,
        )
        .await;
        assert!(title.contains(".mare") && title.contains(".git"), "{title}");
        assert!(item.contains("this session"), "{item}");
        assert!(content.contains("[sandbox: PARTIAL"), "{content}");
        assert_eq!(next, "allow");
        assert_eq!(rules, 0);
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn gap_dialog_shows_every_other_ask_in_either_listener_order() {
    local(async {
        for priority in [1000_i64, -1000] {
            let mut env = TestEnv::new().await;
            env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
            let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
            global(&h, "PRIORITY", priority);
            let (title, prompts, first, second): (String, i64, bool, bool) = eval(&h, r#"
              C:on("tool/before", function(call)
                if call.name == "bash" then return { decision = "ask", reason = "organization requires ticket",
                  amendment = { kind = "other", description = "other rule" } } end
              end, { priority = PRIORITY })
              local title, prompts = "", 0
              mare.ui.connected = function() return true end
              mare.ui.select = function(o)
                prompts = prompts + 1
                if prompts == 1 then
                  title = o.title
                  for i, item in ipairs(o.items) do
                    local label = type(item) == "table" and item.label or item
                    if label:find("protection gap for this session", 1, true) then return i end
                  end
                end
                return nil
              end
              local a = T:execute(nil, { id = "first", name = "bash", arguments = { command = "touch multi-ask-first" } }, {})
              local b = T:execute(nil, { id = "second", name = "bash", arguments = { command = "touch multi-ask-second" } }, {})
              return title, prompts, a.is_error ~= true, b.refused == true
            "#).await;
            assert!(title.contains("organization requires ticket") && title.contains(".mare"), "priority={priority}, {title}");
            assert_eq!(prompts, 2, "priority={priority}, {title}");
            assert!(first && second, "priority={priority}, {title}");
            assert!(env.cwd.join("multi-ask-first").exists());
            assert!(!env.cwd.join("multi-ask-second").exists());
            h.shutdown().await;
        }
    }).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn gap_dialog_shows_permission_verdict_asks_without_remembering_them() {
    local(async {
        for priority in [1000_i64, -1000] {
            let mut env = TestEnv::new().await;
            env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
            let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
            global(&h, "PRIORITY", priority);
            let (title, prompts, first, second): (String, i64, bool, bool) = eval(&h, r#"
              C:on("permission/verdict", function() return { decision = "ask", reason = "organization ticket" } end,
                { priority = PRIORITY })
              C:on("permission/verdict", function() return { decision = "ask", reason = "security review" } end,
                { priority = -PRIORITY })
              C:on("permission/verdict", function() return { decision = "ask" } end)
              local title, prompts = "", 0
              mare.ui.connected = function() return true end
              mare.ui.select = function(o)
                prompts = prompts + 1
                if prompts == 1 then
                  title = o.title
                  for i, item in ipairs(o.items) do
                    local label = type(item) == "table" and item.label or item
                    if label:find("protection gap for this session", 1, true) then return i end
                  end
                end
                return nil
              end
              local a = T:execute(nil, { id = "first", name = "bash", arguments = { command = "printf x >> inner-ask-first" } }, {})
              local b = T:execute(nil, { id = "second", name = "bash", arguments = { command = "printf x >> inner-ask-first" } }, {})
              return title, prompts, a.is_error ~= true, b.refused == true
            "#).await;
            assert!(title.contains("organization ticket") && title.contains("security review") && title.contains("requires approval") && title.contains(".mare"), "priority={priority}, {title}");
            assert_eq!(prompts, 2, "priority={priority}, {title}");
            assert!(first && second, "priority={priority}, {title}");
            assert_eq!(std::fs::read_to_string(env.cwd.join("inner-ask-first")).unwrap(), "x");
            h.shutdown().await;
        }
    }).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn permission_verdict_ask_cannot_override_forbidden_rule() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let (refused, prompts): (bool, i64) = eval(&h, r#"
            P:add_rules(C, { { argv = { "touch" }, decision = "forbidden" } })
            C:on("permission/verdict", function() return { decision = "ask", reason = "organization ticket" } end)
            local prompts = 0
            C:on("tool/approval", function() prompts = prompts + 1; return { decision = "allow" } end)
            local r = T:execute(nil, { id = "forbidden", name = "bash", arguments = { command = "touch forbidden-inner-ask" } }, {})
            return r.refused == true, prompts
        "#).await;
        assert!(refused);
        assert_eq!(prompts, 0);
        assert!(!env.cwd.join("forbidden-inner-ask").exists());
        h.shutdown().await;
    }).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn session_switch_during_gap_prompt_voids_the_answer() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        exec(&h, VOTE).await;
        let (refused, prompts, next): (bool, i64, String) = eval(
            &h,
            r#"
            local prompts = 0
            local result = T:execute(nil, { id = "switch", name = "bash", arguments = { command = "printf one" } }, {
              approve = function(_, _, verdict)
                prompts = prompts + 1
                if prompts == 1 then
                  C:emit("session/loaded", {})
                  return { decision = "allow_amend", amendment = verdict.amendment }
                end
                return { decision = "deny" }
              end,
            })
            return result.refused == true, prompts, VOTE(BASH("printf later")).decision
        "#,
        )
        .await;
        assert!(refused);
        assert_eq!(prompts, 2);
        assert_eq!(next, "ask");
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn parent_forbidden_added_after_child_vote_cannot_be_bypassed_by_gap_approval() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let (asked, events, messages): (i64, i64, String) = eval(
            &h,
            r#"
            local asked, events = 0, 0
            C:on("agent/child-approval", function()
              events = events + 1
              P:add_rules(C, { { argv = { "touch" }, decision = "forbidden" } })
            end)
            C:on("tool/approval", function(_, _, v)
              asked = asked + 1
              return { decision = "allow", grant = "allow_amend", amendment = v.amendment }
            end)
            local script = {
              { tool_calls = { { name = "bash", arguments = { command = "touch parent-deny-marker" } } } },
              { text = "done" },
            }
            local agent = mare.agent.spawn({ prompt = "child", no_session = true,
              config = { model = "faux/echo", plugins = { ["provider-faux"] = { script_json = mare.json.encode(script) } } } })
            local r = agent:wait()
            return asked, events, mare.json.encode(r.messages)
        "#,
        )
        .await;
        assert_eq!(events, 1, "{messages}");
        assert_eq!(asked, 0, "parent forbidden must preempt approval: {messages}");
        assert!(!env.cwd.join("parent-deny-marker").exists(), "{messages}");
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn parent_forbidden_added_during_gap_dialog_wins_over_answer() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let (asked, messages): (i64, String) = eval(&h, r#"
          local asked = 0
          C:on("tool/approval", function(_, _, v)
            asked = asked + 1
            P:add_rules(C, { { argv = { "touch" }, decision = "forbidden" } })
            return { decision = "allow", grant = "allow_amend", amendment = v.amendment }
          end)
          local script = { { tool_calls = { { name = "bash", arguments = { command = "touch parent-dialog-deny" } } } }, { text = "done" } }
          local a = mare.agent.spawn({ prompt = "child", no_session = true,
            config = { model = "faux/echo", plugins = { ["provider-faux"] = { script_json = mare.json.encode(script) } } } })
          local result = a:wait()
          return asked, mare.json.encode(result.messages)
        "#).await;
        assert_eq!(asked, 1, "{messages}");
        assert!(!env.cwd.join("parent-dialog-deny").exists(), "{messages}");
        assert!(messages.contains("forbidden"), "{messages}");
        h.shutdown().await;
    }).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn child_gap_choice_does_not_lift_parent_write_ceiling_on_first_call() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let outside = tempfile::tempdir().unwrap();
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        global(&h, "OUTSIDE", outside.path().to_string_lossy().to_string());
        let (asked, messages): (i64, String) = eval(
            &h,
            r#"
            local asked = 0
            C:on("tool/approval", function(_, _, v)
              asked = asked + 1
              return { decision = "allow", grant = "allow_amend", amendment = v.amendment }
            end)
            local script = {
              { tool_calls = { { name = "bash", arguments = {
                command = "touch " .. OUTSIDE .. "/gap-escape",
                sandbox_permissions = "write:" .. OUTSIDE, justification = "request extra directory"
              } } } },
              { text = "done" },
            }
            local agent = mare.agent.spawn({ prompt = "child", no_session = true,
              config = { model = "faux/echo", plugins = { ["provider-faux"] = { script_json = mare.json.encode(script) } } } })
            local r = agent:wait()
            return asked, mare.json.encode(r.messages)
        "#,
        )
        .await;
        assert_eq!(asked, 1, "{messages}");
        assert!(
            !outside.path().join("gap-escape").exists(),
            "gap acceptance widened the parent's write ceiling: {messages}"
        );
        assert!(messages.contains("[sandbox: PARTIAL"), "{messages}");
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn child_gap_choice_does_not_lift_parent_network_ceiling_on_first_call() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(std::net::TcpStream::connect(addr).expect("listener must be reachable without a sandbox"));
        drop(listener.accept().unwrap());
        listener.set_nonblocking(true).unwrap();
        let h = host(&env, true, json!({ "network": false }), json!({ "no_session": true })).await;
        global(&h, "PORT", i64::from(addr.port()));
        let (asked, messages): (i64, String) = eval(
            &h,
            r#"
            local asked = 0
            C:on("tool/approval", function(_, _, v)
              asked = asked + 1
              return { decision = "allow", grant = "allow_amend", amendment = v.amendment }
            end)
            local command = "printf x > network-started; printf x > /dev/tcp/127.0.0.1/" .. PORT
            local script = { { tool_calls = { { name = "bash", arguments = { command = command } } } }, { text = "done" } }
            local agent = mare.agent.spawn({ prompt = "child", no_session = true,
              config = { model = "faux/echo", plugins = { ["provider-faux"] = { script_json = mare.json.encode(script) } } } })
            local r = agent:wait()
            return asked, mare.json.encode(r.messages)
        "#,
        )
        .await;
        assert_eq!(asked, 1, "{messages}");
        assert!(env.cwd.join("network-started").exists(), "the command did not start: {messages}");
        assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock), "the child connected");
        assert!(messages.contains("[sandbox: PARTIAL"), "{messages}");
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn main_gap_choice_does_not_grant_requested_network_on_first_call() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(std::net::TcpStream::connect(addr).expect("listener must be reachable without a sandbox"));
        drop(listener.accept().unwrap());
        listener.set_nonblocking(true).unwrap();
        let h = host(&env, true, json!({ "network": false }), json!({ "no_session": true })).await;
        global(&h, "PORT", i64::from(addr.port()));
        let (asked, content): (i64, String) = eval(
            &h,
            r#"
            local asked = 0
            local command = "printf x > main-network-started; printf x > /dev/tcp/127.0.0.1/" .. PORT
            local r = T:execute(nil, { id = "main-network", name = "bash", arguments = {
              command = command, sandbox_permissions = "network", justification = "request network" } }, {
              approve = function(_, _, v)
                asked = asked + 1
                return { decision = "allow_amend", amendment = v.amendment }
              end,
            })
            return asked, tostring(r.content)
        "#,
        )
        .await;
        assert_eq!(asked, 1, "{content}");
        assert!(env.cwd.join("main-network-started").exists(), "the command did not start: {content}");
        assert!(
            matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "the command connected"
        );
        assert!(content.contains("[sandbox: PARTIAL"), "{content}");
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn gap_approval_keeps_a_callers_read_only_constraint() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({ "no_session": true })).await;
        let (asked, content, enforcement, session_partial): (i64, String, String, bool) = eval(&h, r#"
          local asked = 0
          local r = T:execute(nil, { id = "read-only-gap", name = "bash", arguments = {
            command = "printf STARTED; touch gap-readonly-marker" } }, {
            sandbox = "read-only",
            approve = function(_, _, v) asked = asked + 1; return { decision = "allow_amend", amendment = v.amendment } end,
          })
          return asked, tostring(r.content), tostring(r.details and r.details.sandbox and r.details.sandbox.enforcement),
            P:_is_partial()
        "#).await;
        assert_eq!(asked, 1, "{content}");
        assert!(content.contains("STARTED"), "the read-only command did not start: {content}");
        assert!(!env.cwd.join("gap-readonly-marker").exists(), "{content}");
        assert_eq!(enforcement, "full", "read-only did not need the fs_protect capability: {content}");
        assert!(session_partial, "the broader session still retains the accepted protection gap");
        h.shutdown().await;
    }).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn session_switch_revokes_gap_before_first_published_event() {
    local(async {
        for action in ["fork", "load", "new"] {
            let mut env = TestEnv::new().await;
            env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
            let h = host(&env, true, json!({ "network": true }), json!({})).await;
            global(&h, "ACTION", action);
            let (before, during, decision, result): (bool, bool, String, String) = eval(&h, r#"
              local result = T:execute(nil, { id = 'old', name = 'bash', arguments = { command = 'printf old' } }, {
                on_state = function() return true end,
                approve = function(_, _, v) return { decision = 'allow_amend', amendment = v.amendment } end,
              })
              local before = mare.proc.sandbox._gap_has(mare.proc.sandbox.current())
              assert(S:record(nil, 'seed', {}, {persist=true}))
              local path = S:info(nil).path
              local during, decision
              C:on('agent/messages-replaced', function()
                during = mare.proc.sandbox._gap_has(mare.proc.sandbox.current())
                decision = C:policy('tool/before', { id = 'new', name = 'bash', arguments = { command = 'printf new' } }, {}).decision
              end)
              if ACTION == 'fork' then S:fork(nil, nil, true)
              elseif ACTION == 'load' then S:load(nil, path)
              else S:new(nil) end
              return before, during, decision, mare.json.encode(result)
            "#).await;
            assert!(before, "{action}: the old session must have an accepted gap: {result}");
            assert!(!during, "{action}: the old session gap survived publication");
            if action == "fork" {
                assert_eq!(decision, "ask", "{action}");
            }
            h.shutdown().await;
        }
    }).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn failed_session_publication_keeps_the_old_gap() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        let h = host(&env, true, json!({ "network": true }), json!({})).await;
        let (before, switched, after): (bool, bool, bool) = eval(
            &h,
            r#"
          T:execute(nil, { id = 'old', name = 'bash', arguments = { command = 'printf old' } }, {
            on_state = function() return true end,
            approve = function(_, _, v) return { decision = 'allow_amend', amendment = v.amendment } end,
          })
          local before = mare.proc.sandbox._gap_has(mare.proc.sandbox.current())
          A.adopt_session = function() error('injected adoption failure') end
          local switched = pcall(S.new, S, nil)
          return before, switched, mare.proc.sandbox._gap_has(mare.proc.sandbox.current())
        "#,
        )
        .await;
        assert!(before && !switched && after);
        h.shutdown().await;
    })
    .await
}
