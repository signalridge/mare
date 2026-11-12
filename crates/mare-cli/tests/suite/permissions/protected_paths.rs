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
        assert!(!mare_dir, ".mare is read-only, even before it exists");
        assert!(granted, "an explicit write:.git grant makes it writable");

        // Keep the missing-path policy assertion above, then create its mount target so the
        // bubblewrap process-level test exercises strict protection without accepting a gap.
        std::fs::create_dir(env.cwd.join(".mare")).unwrap();
        // the kernel profile agrees (Seatbelt / bubblewrap carve-outs), not just the policy layer
        let mech: String = eval(&h, "return mare.proc.sandbox.capabilities().mechanism").await;
        if mech == "seatbelt" || mech == "bwrap" {
            let (blocked, allowed): (i64, i64) = eval(
                &h,
                r#"local a = mare.proc.run({ cmd = "sh", args = { "-c", "echo x > .git/hooks/pre-commit" }, sandbox = "workspace-write" })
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
