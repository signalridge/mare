//! Paths that stay protected: git and mare metadata, credentials, missing roots.

use super::*;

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
