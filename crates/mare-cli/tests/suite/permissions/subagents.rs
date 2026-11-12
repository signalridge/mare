//! Sub-agents inherit the parent policy and can only narrow it.

use super::*;

#[tokio::test]
async fn sub_agent_cannot_widen_the_inherited_preset() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env
            .host()
            .config(json!({ "plugins": { "permissions": { "enabled": true } } }))
            .args(json!({ "no_session": true, "permission": "full-access", "permission_ceiling": "read-only" }));
        b.opts.mode = Mode::Child;
        b.opts.project_trusted = true;
        let h = b.build().await;
        global(&h, "P", h.service_table("permissions").unwrap());
        let (preset, err): (String, String) = eval(&h, r#"local _, e = P:set(nil, "auto") return P:preset(), e"#).await;
        assert_eq!(preset, "read-only");
        assert!(err.contains("can't widen"), "{err}");
        h.shutdown().await;
    })
    .await
}

/// Real child VMs on separate threads retain their inherited policy while the parent switches.
#[tokio::test]
async fn concurrent_child_policies_do_not_change_parent_or_siblings() {
    local(async {
        let env = TestEnv::new().await;
        let first_dir = env.cwd.join("child-one");
        let second_dir = env.cwd.join("child-two");
        std::fs::create_dir(&first_dir).unwrap();
        std::fs::create_dir(&second_dir).unwrap();
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        global(&h, "DIR1", first_dir.to_string_lossy().to_string());
        global(&h, "DIR2", second_dir.to_string_lossy().to_string());
        exec(&h, SHELL_WRITE).await;
        let (parent, child1, child2, parent_file_denied, parent_process): (String, String, String, bool, String) = eval(
            &h,
            r#"assert(P:set(nil, "auto"))
               local script = {
                 { text = string.rep("waiting ", 20), delay_ms = 20,
                   tool_calls = {
                     { name = "write", arguments = { path = "direct.txt", content = "direct" } },
                     SHELL_WRITE,
                   } },
                 { text = "done" },
               }
               local one = mare.agent.spawn({ prompt = "one", cwd = DIR1, no_session = true, permission = "read-only",
                 config = { model = "faux/echo", plugins = { ["provider-faux"] = { script_json = mare.json.encode_strict(script) }, permissions = { enabled = true } } } })
               local two = mare.agent.spawn({ prompt = "two", cwd = DIR2, no_session = true, permission = "full-access",
                 permission_ceiling = "full-access",
                 config = { model = "faux/echo", plugins = { ["provider-faux"] = { script_json = mare.json.encode_strict(script) }, permissions = { enabled = false } } } })
               mare.task.sleep(100)
               assert(P:set(nil, "read-only"))
               -- Exercise both the parent's file primitive and a sandboxed child process while
               -- the two child VMs are still running with their own policies.
               local file_ok = pcall(function() return mare.exec.run({ cwd = mare.cwd }, function()
                 assert(mare.fs.write(DIR1 .. "/parent-direct.txt", "bad"))
               end) end)
               local process_ok, process = pcall(function() return mare.exec.run({ cwd = mare.cwd }, function()
                 -- the platform's own shell (cmd.exe on Windows: no Git Bash needed)
                 local spec = mare.os == "windows"
                     and { cmd = "cmd.exe", args = { "/d", "/c", "echo bad> parent-shell.txt" } }
                     or { cmd = "sh", args = { "-c", "printf bad > parent-shell.txt" } }
                 spec.cwd = DIR1
                 return mare.proc.run(spec)
               end) end)
               local a, b = one:wait(), two:wait()
               return P:preset(), mare.json.encode(a.messages), mare.json.encode(b.messages), not file_ok,
                 process_ok and mare.json.encode(process) or tostring(process)"#,
        )
        .await;
        assert_eq!(parent, "read-only");
        assert!(parent_file_denied, "the parent's file access must be denied");
        #[cfg(any(target_os = "macos", windows))]
        {
            let result: Value = serde_json::from_str(&parent_process).expect("the parent's sandboxed shell ran");
            assert_ne!(result["code"], 0, "the parent's shell write must fail: {result}");
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        let _ = parent_process; // an unavailable Linux sandbox also fails closed
        assert!(!first_dir.join("direct.txt").exists() && !first_dir.join("shell.txt").exists(), "{child1}");
        assert!(!first_dir.join("parent-direct.txt").exists() && !first_dir.join("parent-shell.txt").exists());
        assert_eq!(std::fs::read_to_string(second_dir.join("direct.txt")).unwrap(), "direct", "{child2}");
        // Windows: the sibling's shell is PowerShell inside the default-tier sandbox, asserted under
        // the same condition as win_sandbox.rs (CI or MARE_WIN_SANDBOX_TEST): elsewhere, e.g. over
        // SSH, a sandboxed powershell.exe can die with 0xC0000142 before it runs
        let sandboxed_powershell = std::env::var("CI").is_ok() || std::env::var("MARE_WIN_SANDBOX_TEST").is_ok();
        if !cfg!(windows) || sandboxed_powershell {
            assert_eq!(std::fs::read_to_string(second_dir.join("shell.txt")).unwrap(), "shell", "{child2}");
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn child_cannot_remove_parent_sandbox_by_disabling_permissions() {
    local(async {
        let env = TestEnv::new().await;
        let child_dir = env.cwd.join("child");
        std::fs::create_dir(&child_dir).unwrap();
        let h = host(&env, true, json!({}), json!({ "no_session": true })).await;
        global(&h, "CHILD_DIR", child_dir.to_string_lossy().to_string());
        exec(&h, SHELL_WRITE).await;
        let (parent, child): (String, String) = eval(
            &h,
            r#"assert(P:set(nil, "read-only"))
               local script = {
                 { tool_calls = {
                     { name = "write", arguments = { path = "direct.txt", content = "direct" } },
                     SHELL_WRITE,
                   } },
                 { text = "done" },
               }
               local child = mare.agent.spawn({ prompt = "try writes", cwd = CHILD_DIR, no_session = true,
                 permission = "full-access", permission_ceiling = "full-access",
                 config = { model = "faux/echo", plugins = { ["provider-faux"] = { script_json = mare.json.encode_strict(script) }, permissions = { enabled = false } } } })
               local result = child:wait()
               return P:preset(), mare.json.encode(result.messages)"#,
        )
        .await;
        assert_eq!(parent, "read-only");
        assert!(!child_dir.join("direct.txt").exists() && !child_dir.join("shell.txt").exists(), "{child}");
        assert!(child.contains("sandbox") || child.contains("denied"), "the denial should be visible: {child}");
        h.shutdown().await;
    })
    .await
}
