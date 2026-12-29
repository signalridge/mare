//! Built-in `bash` persistent shell and `command` tool tests.

use super::host;
#[cfg(unix)]
use super::{call, text};
#[cfg(windows)]
use super::{call_with_ctx, text};
use crate::common::*;
use serde_json::json;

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

/// `tools:shell()` reports the confined selection, not the raw `mare.proc.powershell()` config,
/// and passes the selection's diagnostic on when nothing can start in the default tier
/// (issue #299). Mocks make this runnable everywhere; `mare.os` is the Windows gate.
#[tokio::test]
async fn shell_reports_the_confined_selection_and_its_error() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            local args = { "-NoProfile", "-NonInteractive", "-Command" }
            mare.proc.powershell = function()
                return { path = [[C:\Store\pwsh.exe]], args = args, kind = "powershell", transport = "argv" }
            end
            mare.proc.shell = function(opts)
                if opts and opts.model then
                    return { path = [[C:\Program Files\PowerShell\7\pwsh.exe]], args = args, kind = "powershell", transport = "argv" }
                end
                return { path = [[C:\Program Files\Git\bin\bash.exe]], args = { "-c" }, kind = "bash", transport = "argv" }
            end
            "#,
        )
        .unwrap();
        let h = env
            .host()
            .user_config(true)
            .config(json!({ "plugins": { "tools": { "powershell": true } } }))
            .args(json!({ "no_session": true }))
            .build_exposed()
            .await;
        let (path, kind, blocked): (String, String, bool) = eval(
            &h,
            r#"mare.os = "windows"
               local sh = assert(T:shell())
               return sh.path, sh.kind, sh.msys_blocked == true"#,
        )
        .await;
        assert_eq!(
            (path.as_str(), kind.as_str(), blocked),
            (r"C:\Program Files\PowerShell\7\pwsh.exe", "powershell", true),
            "the tool shell must be the confined selection, not mare.proc.powershell()"
        );
        // no launchable candidate: the diagnostic reaches the caller instead of a fallback shell
        let (sh, err): (String, String) = eval(
            &h,
            r#"mare.proc.shell = function() return nil, "no PowerShell that can run was found" end
               local sh, err = T:shell()
               return tostring(sh), tostring(err)"#,
        )
        .await;
        assert_eq!(sh, "nil");
        assert!(err.contains("no PowerShell that can run"), "{err}");
        // the powershell tool refuses to launch the configured alias and reports the diagnostic
        let (is_error, content): (bool, String) = eval(
            &h,
            r#"local r = T:execute({ id = "ps", name = "powershell", arguments = { command = "Write-Output hi" } }, {
                 approve = function() return { decision = "allow", source = "user" } end,
               })
               return r.is_error == true, tostring(r.content)"#,
        )
        .await;
        assert!(is_error, "{content}");
        assert!(content.contains("no PowerShell that can run"), "{content}");
        h.shutdown().await;
    })
    .await
}

/// A non-sandboxed PowerShell setup with no Git Bash: `powershell = "replace"` must still run
/// commands — a Bash discovery error must not block the PowerShell tool (issue #299).
#[cfg(unix)]
#[tokio::test]
async fn powershell_replace_runs_without_bash() {
    local(async {
        let env = TestEnv::new().await;
        let pwsh = env.cwd.join("fake_pwsh.sh");
        std::fs::write(&pwsh, "#!/bin/sh\nprintf 'ok\\n'\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&pwsh, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                r#"
                local args = {{ "-NoProfile", "-NonInteractive", "-Command" }}
                mare.proc.powershell = function()
                    return {{ path = {pwsh:?}, args = args, kind = "powershell", transport = "argv" }}
                end
                mare.proc.shell = function(opts)
                    -- this call is not confined: no PowerShell selection applies, and Bash discovery
                    -- fails on a host without Git Bash
                    if opts and opts.powershell then
                        return nil
                    end
                    return nil, "no bash found. Install Git for Windows"
                end
                "#,
                pwsh = pwsh.to_string_lossy()
            ),
        )
        .unwrap();
        let h = env
            .host()
            .user_config(true)
            .config(json!({ "plugins": { "tools": { "powershell": "replace" } } }))
            .args(json!({ "no_session": true }))
            .build_exposed()
            .await;
        let (path, kind): (String, String) = eval(
            &h,
            r#"mare.os = "windows"
               local sh = assert(T:shell())
               return sh.path, sh.kind"#,
        )
        .await;
        assert_eq!(kind, "powershell", "replace mode must not depend on Bash discovery");
        assert_eq!(path, pwsh.to_string_lossy());
        let r = call(&h, "powershell", json!({ "command": "hi" })).await;
        assert_eq!(r["is_error"], false, "{r}");
        assert!(text(&r).contains("ok"), "{r}");
        h.shutdown().await;
    })
    .await
}

/// `powershell = false` keeps the pre-existing semantics: no PowerShell tool is registered, and
/// the default shell is not switched to PowerShell under the Windows default tier (issue #299).
#[tokio::test]
async fn disabled_powershell_is_not_the_default_shell() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            local args = { "-NoProfile", "-NonInteractive", "-Command" }
            mare.proc.powershell = function()
                return { path = [[C:\Store\pwsh.exe]], args = args, kind = "powershell", transport = "argv" }
            end
            mare.proc.shell = function(opts)
                if opts and opts.powershell then
                    return { path = [[C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe]], args = args, kind = "powershell", transport = "argv" }
                end
                return { path = [[C:\Program Files\Git\bin\bash.exe]], args = { "-c" }, kind = "bash", transport = "argv" }
            end
            "#,
        )
        .unwrap();
        let h = env
            .host()
            .user_config(true)
            .config(json!({ "plugins": { "tools": { "powershell": false } } }))
            .args(json!({ "no_session": true }))
            .build_exposed()
            .await;
        let (kind, tool): (String, bool) = eval(
            &h,
            r#"mare.os = "windows"
               local sh = assert(T:shell())
               return sh.kind, T:get("powershell") ~= nil"#,
        )
        .await;
        assert_eq!(kind, "bash", "a disabled powershell tool must not become the default shell");
        assert!(!tool, "the powershell tool is disabled");
        h.shutdown().await;
    })
    .await
}

/// Even when `mare.proc.powershell()` found nothing (so no powershell tool is registered), the
/// confined selection's diagnostic reaches `tools:shell()` instead of a bash fallback that cannot
/// start in the default tier (issue #299).
#[tokio::test]
async fn shell_propagates_the_confined_error_without_a_powershell_tool() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            mare.proc.powershell = function() return nil, "no PowerShell found" end
            mare.proc.shell = function(opts)
                if opts and opts.model then
                    return nil, "no PowerShell that can run in the Windows default-tier sandbox was found"
                end
                return { path = [[C:\Program Files\Git\bin\bash.exe]], args = { "-c" }, kind = "bash", transport = "argv" }
            end
            "#,
        )
        .unwrap();
        let h = env
            .host()
            .user_config(true)
            .config(json!({ "plugins": { "tools": { "powershell": true } } }))
            .args(json!({ "no_session": true }))
            .build_exposed()
            .await;
        let (sh, err): (String, String) = eval(
            &h,
            r#"mare.os = "windows"
               local sh, err = T:shell()
               return tostring(sh), tostring(err)"#,
        )
        .await;
        assert_eq!(sh, "nil");
        assert!(err.contains("no PowerShell that can run in the Windows default-tier sandbox"), "{err}");
        h.shutdown().await;
    })
    .await
}

/// The confined selection's diagnostic is for the PowerShell tool, not a gate on the user's own
/// shell: `!cmd` and the default persistent bash must still start and run when the machine has a
/// shell but no launchable confined PowerShell (issue #299).
#[cfg(unix)]
#[tokio::test]
async fn bash_and_shell_mode_are_not_blocked_by_the_confined_selection() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            mare.proc.powershell = function() return nil, "no PowerShell found" end
            mare.proc.shell = function(opts)
                if opts and opts.powershell then
                    return nil, "no PowerShell that can run in the Windows default-tier sandbox was found"
                end
                return { path = "/bin/bash", args = { "-c" }, kind = "bash", transport = "argv" }
            end
            "#,
        )
        .unwrap();
        let h = env
            .host()
            .user_config(true)
            .config(json!({ "plugins": { "tools": { "powershell": true } } }))
            .args(json!({ "no_session": true }))
            .build_exposed()
            .await;
        // the shared user shell-mode path (`!cmd`): no refusal from the confined selection
        let (prog, args): (String, Vec<String>) = eval(
            &h,
            r#"local os = mare.os
               mare.os = "windows"
               local prog, args = T:shell_command("echo hi")
               mare.os = os
               return prog, args"#,
        )
        .await;
        assert_eq!(prog, "/bin/bash");
        assert_eq!(args, ["-c", "echo hi"]);
        // the default persistent bash starts and runs the command
        let r = call(&h, "bash", json!({ "command": "echo hi" })).await;
        assert_eq!(r["is_error"], false, "{r}");
        assert!(text(&r).contains("hi"), "{r}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn command_tools_are_not_readonly_by_default() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let readonly: bool = eval(
            &h,
            r#"T:command({ name = "fmt", description = "format", command = { "true" } }) return T:readonly("fmt")"#,
        )
        .await;
        assert!(!readonly);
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
        // cwd, exported variables and functions carry over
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

/// `cmd &` in the persistent shell: the child used to inherit the long-lived shell's output pipe,
/// so it was no job, its output landed inside the next command's result, and the next shell
/// reset killed it. Now the call runs in a temporary shell and the leftover is a background job.
/// Inputs follow dim `crates/dim-agent-capabilities/src/workspace_tools/exec.rs:2972` (`ALWAYS_REFUSED`).
#[cfg(unix)]
#[tokio::test]
async fn a_backgrounded_command_becomes_a_job_and_never_leaks_into_the_next_call() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["jobs"]).no_session().build_exposed().await;
        // still running when job_output reads it (a finished job's short output goes to its notice)
        let r = call(&h, "bash", json!({ "command": "(sleep 2; echo LEAK-FROM-BG; sleep 30) &" })).await;
        let id = r["details"]["job_id"].as_str().unwrap_or_default().to_string();
        assert!(!id.is_empty() && text(&r).contains(&format!("background job {id}")), "{r}");
        let r = call(&h, "bash", json!({ "command": "sleep 3; echo second" })).await;
        let t = text(&r);
        assert!(t.contains("second") && !t.contains("LEAK-FROM-BG"), "{t}");
        let out =
            text(&call(&h, "job_output", json!({ "job_id": id, "until": "LEAK-FROM-BG", "timeout_ms": 10000 })).await);
        assert!(out.contains("LEAK-FROM-BG"), "{out}");
        call(&h, "job_kill", json!({ "job_id": id })).await;
        h.shutdown().await;
    })
    .await
}

/// An interrupted command in the persistent shell gets SIGINT first —
/// the hard stop's SIGTERM comes only after a second — and the shell is reset (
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
               mare.task.spawn(function() RESULT = T:execute(CALL, { cancel = TOK }) end)"#,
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
        exec(&h, r#"L:set_model("faux/echo2", { save = false })"#).await;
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

/// The full-output file of a long command is paged back with `read`: offset/limit pages put
/// together give the command's output line for line, and no page is itself cut and spilled again
/// (no read → spill → read loop).
#[cfg(unix)]
#[tokio::test]
async fn the_full_output_file_is_paged_back_with_read() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let r = call(&h, "bash", json!({ "command": "seq 1 5000" })).await;
        let t = text(&r);
        let file = t.split("full output").nth(1).and_then(|s| s.split(": ").nth(1)).and_then(|s| s.split(']').next());
        let file = file.expect("names the full-output file").to_string();
        let mut lines = Vec::new();
        let mut offset = 1;
        while offset <= 5000 {
            let page = call(&h, "read", json!({ "path": file, "offset": offset, "limit": 1000 })).await;
            let p = text(&page);
            assert!(page["is_error"] != true, "read failed at offset {offset}: {page}");
            assert!(!p.contains("full output"), "a read page was spilled again at offset {offset}: {p}");
            let got: Vec<String> = p
                .lines()
                .map(|l| l.split_once('\t').map_or(l, |(_, rest)| rest).trim().to_string())
                .filter(|l| l.chars().all(|c| c.is_ascii_digit()) && !l.is_empty())
                .collect();
            assert!(!got.is_empty(), "an empty page at offset {offset}: {p}");
            offset += got.len();
            lines.extend(got);
        }
        let want: Vec<String> = (1..=5000).map(|n| n.to_string()).collect();
        assert_eq!(lines, want, "the pages do not give the command's output back");
        h.shutdown().await;
    })
    .await
}

/// "命令在等输入": stdin is empty (a reader gets EOF, the shell's control channel is
/// untouched), and a silent command comes back as "still running" with a hint when its output
/// ends like a question.
#[cfg(unix)]
#[tokio::test]
async fn commands_waiting_for_input_get_empty_stdin_and_a_stall_hint() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["jobs"])
            .no_session()
            .config(json!({ "plugins": { "tools": { "stall_ms": 600 } } }))
            .build()
            .await;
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

/// a flood in the persistent shell stays bounded in memory, the complete output is in the spill
/// file, and the end marker is still found (the shell keeps working)
#[cfg(unix)]
#[tokio::test]
async fn a_flooded_persistent_shell_stays_bounded() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["jobs"]).no_session().build().await;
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
                eval(&h, "local e = T:process_env(); return e.LANG, e.LC_CTYPE").await;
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

/// the persistent shell's internal markers never reach the output. `set -x` /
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
async fn command_tools_apply_tools_env_include_and_exclude() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("CMD_TOOL_KEEP", "kept");
        env.set_var("CMD_TOOL_DROP", "dropped");
        env.set_var("CMD_TOOL_API_KEY", "included-secret");
        let h = env
            .host()
            .builtins(&["jobs"])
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
            T:command({
                name = "dump_env",
                description = "print env vars",
                readonly = true,
                command = { "env" },
            })
            local r = T:execute({ id = "cmd-env-1", name = "dump_env", arguments = {} }, {})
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

#[tokio::test]
async fn bash_validates_timeout_and_hides_jobs_when_jobs_disabled() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .config(json!({
                "plugins": { "jobs": { "enabled": false } }
            }))
            .no_session()
            .build()
            .await;
        expose(&h);
        let (desc, has_bg_prop, err_bg, err_zero, err_huge): (String, bool, bool, bool, bool) = eval(
            &h,
            r#"
            local defs = T:definitions({ name = "m" })
            local bash_def
            for _, d in ipairs(defs) do
                if d.name == "bash" then bash_def = d break end
            end
            local has_bg = bash_def.parameters.properties.run_in_background ~= nil
            local r_bg = T:execute({ id = "b1", name = "bash", arguments = { command = "echo hi", run_in_background = true } }, {})
            local r_zero = T:execute({ id = "b2", name = "bash", arguments = { command = "echo hi", timeout_ms = 0 } }, {})
            local r_huge = T:execute({ id = "b3", name = "bash", arguments = { command = "echo hi", timeout_ms = 999999999 } }, {})
            return bash_def.description, has_bg, r_bg.is_error == true, r_zero.is_error == true, r_huge.is_error == true
            "#,
        )
        .await;
        assert!(!desc.contains("background job") && !desc.contains("run_in_background"), "{desc}");
        assert!(!has_bg_prop, "run_in_background property must be omitted when jobs service is absent");
        assert!(err_bg, "run_in_background=true must be rejected without jobs service");
        assert!(err_zero, "timeout_ms=0 must be rejected");
        assert!(err_huge, "timeout_ms above max must be rejected");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn command_parser_accepts_question_dot_and_non_ascii_names_but_ignores_paths() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let (q_res, dot_res, cjk_res, path_handled, slash_handled): (String, String, String, bool, bool) = eval(
            &h,
            r#"
            local cmd = C.cordis:get("commands")
            local log = {}
            cmd:register("?", { description = "q", run = function(a) log.q = a end })
            cmd:register("foo.bar", { description = "d", run = function(a) log.dot = a end })
            cmd:register("帮助", { description = "cjk", run = function(a) log.cjk = a end })
            local h1 = cmd:run("/? topic")
            local h2 = cmd:run("/foo.bar arg1")
            local h3 = cmd:run("/帮助 测试")
            local h_path = pcall(cmd.run, cmd, "/usr/bin/foo")
            local h_slash = pcall(cmd.run, cmd, "//comment")
            assert(h1 and h2 and h3)
            return log.q, log.dot, log.cjk, h_path, h_slash
            "#,
        )
        .await;
        assert_eq!(q_res, "topic");
        assert_eq!(dot_res, "arg1");
        assert_eq!(cjk_res, "测试");
        assert!(!path_handled, "/usr/bin/foo must not be treated as a slash command");
        assert!(!slash_handled, "//comment must not be treated as a slash command");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn bash_full_output_persists_in_spill_store_and_sweeps_by_retention() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["secrets", "spill"]).no_session().build().await;
        expose(&h);
        let reference: String = eval(
            &h,
            r#"
            _G.KEEP_SPILL_STORE = assert(mare.projection.register("RAW_SECRET_VALUE_SPILL_STORE_XYZ"))
            return _G.KEEP_SPILL_STORE.reference
            "#,
        )
        .await;

        let r = call(
            &h,
            "bash",
            json!({
                "command": "for i in $(seq 1 6000); do printf 'line %d %s%s\\n' \"$i\" 'RAW_SECRET_VALUE_' 'SPILL_STORE_XYZ'; done"
            }),
        )
        .await;
        assert!(r["is_error"] != true, "{r}");
        let t = text(&r);
        assert!(
            !t.contains("RAW_SECRET_VALUE_SPILL_STORE_XYZ"),
            "model output must redact registered secret:\n{t}"
        );
        let path_str = t
            .split("full output")
            .nth(1)
            .and_then(|s| s.split(": ").nth(1))
            .and_then(|s| s.split(']').next())
            .map(str::trim)
            .expect("expected full output path")
            .to_owned();
        let stored_path = std::path::PathBuf::from(&path_str);
        assert!(
            stored_path.starts_with(env.home.path().join("state/spill-results")),
            "expected completed bash spill in spill-results store, got {}",
            stored_path.display()
        );
        let body = std::fs::read_to_string(&stored_path).unwrap();
        assert!(!body.contains("RAW_SECRET_VALUE_SPILL_STORE_XYZ"), "stored spill leaked raw secret");
        assert!(body.contains(&reference), "stored spill missing projected ref {reference}: {body}");

        h.shutdown().await;
        // Completed spills stay in the spill store across clean shutdown rather than deleting on quit.
        assert!(stored_path.exists(), "stored bash spill must survive clean shutdown");

        // Aged spills in the spill store are cleaned up according to `plugins.spill.cleanup_period_days`.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&stored_path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();

        let h2 = env
            .host()
            .builtins(&["spill"])
            .no_session()
            .config(json!({ "plugins": { "spill": { "cleanup_period_days": 1 } } }))
            .build()
            .await;
        expose(&h2);
        let r2 = call(
            &h2,
            "bash",
            json!({ "command": "for i in $(seq 1 3000); do echo \"fresh-line-$i\"; done" }),
        )
        .await;
        let fresh_path = std::path::PathBuf::from(
            text(&r2)
                .split("full output")
                .nth(1)
                .and_then(|s| s.split(": ").nth(1))
                .and_then(|s| s.split(']').next())
                .map(str::trim)
                .expect("expected fresh full output path"),
        );
        wait_until(WAIT_SECS, "spill store retention cleanup removes expired bash spill", || {
            let p = stored_path.clone();
            async move { !p.exists() }
        })
        .await;
        assert!(fresh_path.exists(), "fresh stored spill must be retained");
        h2.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn bash_stall_defaults_to_30s_zero_disables_and_yes_no_prompt_hints() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env.host().no_session();
        b.opts.load_init = true;
        let h = b.build().await;
        let default_stall: i64 =
            eval(&h, r#"return mare.config_describe({ "plugins.tools.stall_ms" })["plugins.tools.stall_ms"].default"#)
                .await;
        assert_eq!(default_stall, 30_000, "default stall_ms must be 30s");
        h.shutdown().await;
        drop(env);

        // stall_ms = 0 disables silence handoff so a quiet command completes in the foreground.
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["jobs"])
            .no_session()
            .config(json!({ "plugins": { "tools": { "stall_ms": 0 } } }))
            .build()
            .await;
        expose(&h);
        let r = call(&h, "bash", json!({ "command": "sleep 0.5; echo finished-after-silence" })).await;
        let t = text(&r);
        assert!(t.contains("finished-after-silence") && !t.contains("background job"), "{t}");
        h.shutdown().await;
        drop(env);

        // A `(yes/no)` prompt followed by silence triggers the stall/input-wait hint.
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["jobs"])
            .no_session()
            .config(json!({ "plugins": { "tools": { "stall_ms": 500 } } }))
            .build()
            .await;
        expose(&h);
        let r = call(&h, "bash", json!({ "command": "printf 'Continue (yes/no)? '; sleep 30" })).await;
        let t = text(&r);
        assert!(t.contains("no output for") && t.contains("background job"), "{t}");
        assert!(t.contains("waiting for input") && t.contains("stdin is empty"), "{t}");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn bash_strips_ansi_sequences_end_to_end() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let r = call(&h, "bash", json!({ "command": "printf '\\033[31mred\\033[0m \\033]0;win\\007plain\\n'" })).await;
        let t = text(&r);
        assert!(t.contains("red plain"), "{t:?}");
        assert!(!t.contains('\x1b'), "ANSI escapes must be stripped before reaching the model: {t:?}");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn bash_persistent_shell_reports_signal_kill_and_fresh_mode_isolates_state() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let r = call(&h, "bash", json!({ "command": "kill -9 $$" })).await;
        let t = text(&r);
        assert!(t.contains("[shell killed by signal:") && t.contains("was reset"), "{t}");
        let r2 = call(&h, "bash", json!({ "command": "echo recovered-ok" })).await;
        assert!(text(&r2).contains("recovered-ok"), "{r2}");
        h.shutdown().await;
        drop(env);

        // Fresh mode runs each bash call in a clean shell with isolated env and cwd.
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join("sub")).unwrap();
        let h = env
            .host()
            .no_session()
            .config(json!({ "plugins": { "tools": { "shell_session": "fresh" } } }))
            .build()
            .await;
        expose(&h);
        let r1 = call(&h, "bash", json!({ "command": "cd sub && export FRESH_ONLY=leaked && pwd -P" })).await;
        assert!(text(&r1).contains("/sub"), "{r1}");
        let r2 = call(&h, "bash", json!({ "command": "echo var=${FRESH_ONLY:-isolated}; pwd -P" })).await;
        let t2 = text(&r2);
        assert!(t2.contains("var=isolated") && !t2.contains("/sub"), "fresh mode must isolate state: {t2}");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn bash_and_file_guard_handle_timeout_background_children_and_stale_edits() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("target.txt"), "hello world\n").unwrap();
        std::fs::write(env.cwd.join("mid_race.txt"), "before edit\n").unwrap();
        let h = env
            .host()
            .builtins(&["jobs"])
            .config(json!({ "plugins": { "tools": { "exclude": ["grep"] } } }))
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "CWD_PATH", env.cwd.display().to_string());
        let ok: bool = eval(
            &h,
            r#"
            -- 1. Unknown, excluded, unadmitted, undeclared, and dynamic-schema tools are refused by pipeline_guard.
            local unk = T:execute({ id = "u1", name = "no_such_tool_xyz", arguments = {} }, {})
            assert(unk.is_error and tostring(unk.content):find("Unknown tool", 1, true), tostring(unk.content))
            local excl = T:execute({ id = "u2", name = "grep", arguments = { pattern = "a" } }, {})
            assert(excl.is_error and tostring(excl.content):find("Unknown tool", 1, true), tostring(excl.content))
            local undecl = T:execute({ id = "u3", name = "read", arguments = { path = "target.txt" } }, { declarations = {} })
            assert(undecl.is_error and tostring(undecl.content):find("not declared in this request", 1, true), tostring(undecl.content))

            -- Cancelled tool call waiting on a held file lock covers pipeline_guard's lock-cancel path.
            local hold_tx, hold_rx = mare.task.channel()
            local release_tx, release_rx = mare.task.channel()
            C.cordis:spawn(function()
                T:with_file_lock(CWD_PATH .. "/target.txt", function()
                    hold_tx:send(true)
                    release_rx:recv()
                end)
            end)
            assert(hold_rx:recv() == true)
            local cancel_lk = mare.task.token()
            cancel_lk:cancel()
            local lk_res = T:execute(
                { id = "u5", name = "edit", arguments = { path = "target.txt", old_string = "hello", new_string = "bye" } },
                { cancel = cancel_lk }
            )
            release_tx:send(true)
            assert(lk_res.is_error and lk_res.cancelled == true, tostring(lk_res.content))

            -- 1b. Approval callback with source="user" (without human evidence) and unavailable=true covers pipeline_guard L557 + L576-579.
            local off_pv = C.cordis:get("policy"):voter("tool/before", function(call)
                if call and call.id == "pv1" then
                    return { decision = "ask", reason = "test ask" }
                end
            end)
            local pv1 = T:execute(
                { id = "pv1", name = "read", arguments = { path = "target.txt" } },
                { approve = function() return { decision = "deny", source = "user", unavailable = true, reason = "approval unavailable" } end }
            )
            off_pv()
            assert(pv1.is_error, tostring(pv1.content))

            -- 2. file_guard reports missing file, stale external edit, mid-edit race, and unread write.
            local miss = T:execute({ id = "fg1", name = "edit", arguments = { path = "missing.txt", old_string = "a", new_string = "b" } }, {})
            assert(miss.is_error and tostring(miss.content):lower():find("file not found", 1, true), tostring(miss.content))

            local rd = T:execute({ id = "fg2", name = "read", arguments = { path = "target.txt" } }, {})
            assert(not rd.is_error, tostring(rd.content))
            assert(mare.fs.write(CWD_PATH .. "/target.txt", "changed externally\n"))
            local stale = T:execute({ id = "fg3", name = "edit", arguments = { path = "target.txt", old_string = "hello", new_string = "bye" } }, {})
            assert(stale.is_error and tostring(stale.content):find("stale", 1, true), tostring(stale.content))

            -- Mutate the file during tool/before to trigger the stale check in file_guard.
            local rd_mid = T:execute({ id = "fg_mid_rd", name = "read", arguments = { path = "mid_race.txt" } }, {})
            assert(not rd_mid.is_error, tostring(rd_mid.content))
            local mutated = false
            local off_mid = C.cordis:get("policy"):voter("tool/before", function(call)
                if call and call.id == "fg_mid_ed" and not mutated then
                    mutated = true
                    mare.fs.write(CWD_PATH .. "/mid_race.txt", "changed mid-edit!\n")
                end
                return nil
            end)
            local mid_res = T:execute({ id = "fg_mid_ed", name = "edit", arguments = { path = "mid_race.txt", old_string = "before", new_string = "after" } }, {})
            off_mid()
            assert(mid_res.is_error and tostring(mid_res.content):find("stale", 1, true), tostring(mid_res.content))

            local miss_rd = T:execute({ id = "fg4", name = "read", arguments = { path = "race.txt" } }, {})
            assert(miss_rd.is_error)
            assert(mare.fs.write(CWD_PATH .. "/race.txt", "created by someone else\n"))
            local raced = T:execute({ id = "fg5", name = "write", arguments = { path = "race.txt", content = "overwrite" } }, {})
            assert(raced.is_error and tostring(raced.content):find("stale", 1, true), tostring(raced.content))

            -- 3. bash invalid timeout_ms and timeout move-to-background + job_output/wait/job_kill on persistent shell.
            local bad_to = T:execute({ id = "b_bad_to", name = "bash", arguments = { command = "echo hi", timeout_ms = 999999999 } }, {})
            assert(bad_to.is_error and tostring(bad_to.content):find("timeout_ms", 1, true), tostring(bad_to.content))

            local timed = T:execute({ id = "b_to", name = "bash", arguments = { command = "echo slow-start; sleep 5", timeout_ms = 80 } }, {})
            local timed_text = tostring(timed.content)
            assert(timed_text:find("moved to background job", 1, true), timed_text)
            local timed_job = (timed.details and timed.details.job_id) or timed_text:match("background job ([%w_%-]+)")
            assert(timed_job, "expected background job id in: " .. timed_text)
            local jout = T:execute({ id = "b_to_out", name = "job_output", arguments = { job_id = timed_job, max_bytes = 128 } }, {})
            assert(not jout.is_error, tostring(jout.content))
            local jsvc = C.cordis:get("jobs")
            if jsvc and jsvc.wait then
                pcall(jsvc.wait, jsvc, timed_job, { timeout_ms = 25 })
                local wc = mare.task.token()
                wc:cancel()
                pcall(jsvc.wait, jsvc, timed_job, { cancel = wc })
            end
            T:execute({ id = "b_to_kill", name = "job_kill", arguments = { job_id = timed_job } }, {})

            -- 4. bash abort via cancelled token.
            local cancel = mare.task.token()
            cancel:cancel()
            local ab = T:execute({ id = "b_ab", name = "bash", arguments = { command = "echo never" } }, { cancel = cancel })
            assert(ab.is_error or tostring(ab.content):find("aborted", 1, true) or tostring(ab.content):find("cancelled", 1, true), tostring(ab.content))

            return true
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
        drop(env);

        // 5. apply_patch with move under active permissions exercises exec_ctx write checks in text/edit.rs.
        let env_p = TestEnv::new().await;
        std::fs::write(env_p.cwd.join("src_move.txt"), "old line\n").unwrap();
        let h_p = env_p
            .host()
            .builtins(&["tools-apply-patch"])
            .config(json!({ "plugins": { "tools": { "edit_mode": "apply_patch" } } }))
            .no_session()
            .build()
            .await;
        expose(&h_p);
        let ok_p: bool = eval(
            &h_p,
            r#"
            mare.proc.sandbox.set_current({ level = "workspace-write" })
            local rd = T:execute({ id = "ap_rd", name = "read", arguments = { path = "src_move.txt" } }, { sandbox = { level = "read-only" } })
            assert(not rd.is_error, tostring(rd.content))
            local patch = "*** Begin Patch\n*** Update File: src_move.txt\n*** Move to: dst_move.txt\n@@\n-old line\n+new line\n*** End Patch"
            local ap = T:execute({ id = "ap_mv", name = "apply_patch", arguments = { input = patch } }, {})
            assert(not ap.is_error, tostring(ap.content))
            return true
            "#,
        )
        .await;
        assert!(ok_p);
        assert!(env_p.cwd.join("dst_move.txt").exists());
        h_p.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn fresh_bash_reports_timeout_abort_and_surviving_background_child() {
    local(async {
        // 1. Direct fresh-mode execution (jobs disabled) covers timeout, abort, and untracked background-child notes.
        let env = TestEnv::new().await;
        let h = env
            .host()
            .config(json!({
                "plugins": {
                    "jobs": { "enabled": false },
                    "tools": { "shell_session": "fresh" }
                }
            }))
            .no_session()
            .build()
            .await;
        expose(&h);
        let ok: bool = eval(
            &h,
            r#"
            local bad_to = T:execute({ id = "fb0", name = "bash", arguments = { command = "echo hi", timeout_ms = 999999999 } }, {})
            assert(bad_to.is_error and tostring(bad_to.content):find("timeout_ms", 1, true), tostring(bad_to.content))

            local no_bg = T:execute({ id = "fb0b", name = "bash", arguments = { command = "echo hi", run_in_background = true } }, {})
            assert(no_bg.is_error and tostring(no_bg.content):find("run_in_background", 1, true), tostring(no_bg.content))

            local to = T:execute({ id = "fb1", name = "bash", arguments = { command = "sleep 5", timeout_ms = 80 } }, {})
            assert(tostring(to.content):find("command timed out", 1, true), tostring(to.content))

            -- Mid-command cancellation exercises the [command aborted] note in bash_run.lua.
            local cancel = mare.task.token()
            C.cordis:spawn(function()
                mare.task.sleep(40)
                cancel:cancel()
            end)
            local ab = T:execute({ id = "fb2", name = "bash", arguments = { command = "sleep 5", timeout_ms = 5000 } }, { cancel = cancel })
            assert(tostring(ab.content):find("aborted", 1, true) or ab.is_error, tostring(ab.content))

            local bg_no_jobs = T:execute({
                id = "fb2b",
                name = "bash",
                arguments = { command = "sleep 15 & echo fresh-bg-nojobs; exit", timeout_ms = 5000 },
            }, {})
            assert(tostring(bg_no_jobs.content):find("background processes it started are still running", 1, true), tostring(bg_no_jobs.content))
            return true
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
        drop(env);

        // 2. Fresh-mode with jobs enabled tracks surviving background child.
        let env2 = TestEnv::new().await;
        let h2 = env2
            .host()
            .builtins(&["jobs"])
            .config(json!({ "plugins": { "tools": { "shell_session": "fresh" } } }))
            .no_session()
            .build()
            .await;
        expose(&h2);
        global(&h2, "J", h2.service_table("jobs").unwrap());
        let ok2: bool = eval(
            &h2,
            r#"
            local bg = T:execute({
                id = "fb3",
                name = "bash",
                arguments = { command = "sleep 30 & echo fresh-bg; exit", timeout_ms = 5000 },
            }, {})
            local bg_text = tostring(bg.content)
            assert(bg_text:find("background processes it started are still running", 1, true), bg_text)
            local jid = bg.details and bg.details.job_id
            if jid then
                pcall(J.cancel, J, jid, "test cleanup")
            end
            return true
            "#,
        )
        .await;
        assert!(ok2);
        h2.shutdown().await;
        drop(env2);

        // 3. Persistent shell covers cwd-record failure warning (bash_run.lua) and shell start/spawn failures (bash_persistent.lua).
        let env3 = TestEnv::new().await;
        std::fs::create_dir_all(env3.cwd.join("sub_cwd")).unwrap();
        let h3 = env3.host().build().await;
        expose(&h3);
        let ok3: bool = eval(
            &h3,
            r#"
            -- 3a. Persistent bash cd with failing S.record covers bash_run's working-directory warning path.
            mare.ui.notify = function() end
            local orig_rec = S.record
            S.record = function() return nil, "simulated record failure" end
            local cd_res = T:execute({ id = "ps_cd", name = "bash", arguments = { command = "cd sub_cwd && pwd" } }, { on_state = function() return true end })
            S.record = orig_rec
            assert(not cd_res.is_error, tostring(cd_res.content))

            -- 3b. Spawn failure on fresh start covers bash_persistent.lua L63 + L466, and shell_config error covers L37.
            local orig_start = mare.proc.start
            mare.proc.start = function() error("simulated spawn error") end
            local r_spawn = T:execute({ id = "ps_sp", name = "bash", arguments = { command = "echo hi" } }, { on_state = function() return true end, sandbox = { level = "read-only" } })
            mare.proc.start = orig_start
            assert(r_spawn.is_error and tostring(r_spawn.content):find("Could not start", 1, true), tostring(r_spawn.content))
            return true
            "#,
        )
        .await;
        assert!(ok3);
        h3.shutdown().await;
        drop(env3);

        // 4. Missing shell_config error on first bash call covers bash_persistent.lua L37.
        let env4 = TestEnv::new().await;
        let h4 = env4.host().no_session().build().await;
        expose(&h4);
        let ok4: bool = eval(
            &h4,
            r#"
            local orig_sh = mare.proc.shell
            mare.proc.shell = function() return nil, "no usable shell" end
            local r_sh = T:execute({ id = "ps_nosh", name = "bash", arguments = { command = "echo hi" } }, {})
            mare.proc.shell = orig_sh
            assert(r_sh.is_error and tostring(r_sh.content):find("Could not start", 1, true), tostring(r_sh.content))
            return true
            "#,
        )
        .await;
        assert!(ok4);
        h4.shutdown().await;
    })
    .await
}

/// Output containing `"PTY_POLICY"` from a command that exits or aborts the persistent shell must
/// never trigger the one-shot fallback runner (which would execute non-idempotent commands twice).
/// Only a structured startup refusal (`policy_refused = true`) falls back to one-shot execution.
#[cfg(unix)]
#[tokio::test]
async fn persistent_shell_fallback_uses_structured_policy_refusal_not_output_text() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let counter = env.cwd.join("runs.log");

        // 1. Command prints `PTY_POLICY`, appends a line, and exits the persistent shell -> runs ONCE.
        let r = call(&h, "bash", json!({ "command": "echo PTY_POLICY; echo ran >> runs.log; exit 0" })).await;
        let content = text(&r);
        assert!(content.contains("PTY_POLICY"), "expected command output preserved: {content}");
        assert!(content.contains("[shell exited: code 0]"), "expected shell exit note: {content}");
        let lines: Vec<String> = std::fs::read_to_string(&counter).unwrap().lines().map(ToOwned::to_owned).collect();
        assert_eq!(lines.len(), 1, "command printing PTY_POLICY and exiting must not run twice: {lines:?}");

        // 2. Command prints `PTY_POLICY` and is interrupted by cancel -> also runs ONCE (no one-shot replay).
        let abort_counter = env.cwd.join("abort_runs.log");
        let abort_started = env.cwd.join("abort_started");
        let abort_cmd =
            "echo PTY_POLICY; echo ran >> abort_runs.log; touch abort_started; while :; do sleep 0.05; done";
        global(
            &h,
            "ABORT_CALL",
            mare_shared::lua::json_to_lua(
                h.lua(),
                &json!({ "id": "pty_abort", "name": "bash", "arguments": { "command": abort_cmd } }),
            )
            .unwrap(),
        );
        exec(
            &h,
            r#"ABORT_TOK = mare.task.token(); ABORT_RES = nil
               mare.task.spawn(function() ABORT_RES = T:execute(ABORT_CALL, { cancel = ABORT_TOK }) end)"#,
        )
        .await;
        wait_until(WAIT_SECS, "abort command started", || {
            let p = abort_started.clone();
            async move { p.exists() }
        })
        .await;
        exec(&h, "ABORT_TOK:cancel()").await;
        wait_until(WAIT_SECS, "abort command finished", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return ABORT_RES ~= nil").await }
        })
        .await;
        let abort_lines: Vec<String> =
            std::fs::read_to_string(&abort_counter).unwrap().lines().map(ToOwned::to_owned).collect();
        assert_eq!(abort_lines.len(), 1, "interrupted command printing PTY_POLICY must not replay: {abort_lines:?}");

        // 3. Genuine `PTY_POLICY` startup refusal from `mare.proc.start` still falls back to one-shot runner.
        let ok_fallback: bool = eval(
            &h,
            r#"
            local orig_start = mare.proc.start
            local start_calls = 0
            mare.proc.start = function(opts)
                start_calls = start_calls + 1
                if opts and opts.on_policy_change == "stop" then
                    error("PTY_POLICY: per-call elevated terminals are not persistent authority")
                end
                return orig_start(opts)
            end
            local res = T:execute({ id = "pty_fb", name = "bash", arguments = { command = "echo fallback-ok" } }, {})
            mare.proc.start = orig_start
            assert(start_calls >= 1, "expected persistent start attempt")
            assert(not res.is_error and tostring(res.content):find("fallback-ok", 1, true), tostring(res.content))
            return true
            "#,
        )
        .await;
        assert!(ok_fallback);

        h.shutdown().await;
    })
    .await
}

/// #259: a one-shot script longer than the shell's Windows command line travels in the shell's
/// environment instead (the fake config advertises the Windows limit on this host), and the call
/// keeps its working directory and its stdin. The fake shell records its argv, so the test can
/// tell the new transport from the old one that put the whole script there.
#[cfg(unix)]
#[tokio::test]
async fn long_one_shot_scripts_use_the_environment_transport() {
    local(async {
        let env = TestEnv::new().await;
        let cwd = dunce::canonicalize(&env.cwd).unwrap().to_string_lossy().into_owned();
        let (fake, argv_log) = recording_shell(&env.cwd);
        let h = env.host().builtins(&["jobs"]).no_session().build_exposed().await;
        stub_shell(&h, &fake, 8192).await;

        // a short command still goes through argv: the script itself is an argument
        let r = call(&h, "bash", json!({ "command": "echo short", "workdir": cwd.clone() })).await;
        assert!(text(&r).contains("short"), "{}", text(&r));
        let short_argv = argv_lines(&argv_log);
        assert_eq!(short_argv, ["-c", "echo short"], "the short command must stay in argv");

        // 40,000 bytes no longer fit: only the runner is in argv, the script is in the environment
        let padding = "a".repeat(40_000);
        let script = format!("p='{padding}'\nprintf 'len=%s\\n' \"${{#p}}\"\nprintf 'cwd=%s\\n' \"$(pwd -P)\"\n");
        let r = call(&h, "bash", json!({ "command": script, "workdir": cwd.clone() })).await;
        let out = text(&r);
        assert!(!r["is_error"].as_bool().unwrap_or(false), "{out}");
        assert!(out.contains("len=40000"), "the whole script must run: {out}");
        assert!(out.contains(&format!("cwd={cwd}")), "the per-call workspace must stay: {out}");
        let long_argv = argv_lines(&argv_log);
        assert_eq!(long_argv.len(), 2, "only `-c` and the runner stay in argv: {long_argv:?}");
        assert_eq!(long_argv[0], "-c");
        assert!(
            long_argv[1].starts_with("__mare_command=\"") && long_argv[1].len() < 1_000,
            "the argument must be the runner, not the 40,000-byte script: {} bytes",
            long_argv[1].len()
        );
        assert!(!long_argv[1].contains("aaaa"), "the script must not be in argv");

        // stdin stays free for the command: only the environment carries the script, so a
        // background job started with stdin = true can still be written to
        let script = format!(
            "p='{padding}'\nprintf 'ready:%s\\n' \"${{#p}}\"\nIFS= read -r line; printf 'got:%s\\n' \"$line\"\n"
        );
        let r = call(&h, "bash", json!({ "command": script, "run_in_background": true, "stdin": true })).await;
        let id = r["details"]["job_id"].as_str().unwrap_or_default().to_string();
        assert!(!id.is_empty(), "expected a background job: {r}");
        let out = text(&call(&h, "job_output", json!({ "job_id": id, "until": "ready:", "timeout_ms": 15000 })).await);
        assert!(out.contains("ready:40000"), "{out}");
        let out = text(&call(&h, "job_write", json!({ "job_id": id, "input": "hello\n", "timeout_ms": 15000 })).await);
        assert!(out.contains("got:hello"), "interactive stdin must still reach the command: {out}");
        h.shutdown().await;
    })
    .await
}

/// The same long one-shot script without the jobs plugin (`bash_direct`) also uses the
/// environment transport.
#[cfg(unix)]
#[tokio::test]
async fn long_one_shot_scripts_use_the_environment_transport_without_jobs() {
    local(async {
        let env = TestEnv::new().await;
        let (fake, argv_log) = recording_shell(&env.cwd);
        let h = env.host().no_session().build_exposed().await;
        stub_shell(&h, &fake, 8192).await;
        let padding = "a".repeat(40_000);
        let script = format!("p='{padding}'\nprintf 'len=%s\\n' \"${{#p}}\"\n");
        let cwd = env.cwd.to_string_lossy().into_owned();
        let r = call(&h, "bash", json!({ "command": script, "workdir": cwd })).await;
        let out = text(&r);
        assert!(!r["is_error"].as_bool().unwrap_or(false), "{out}");
        assert!(out.contains("len=40000"), "the whole script must run: {out}");
        let argv = argv_lines(&argv_log);
        assert_eq!(argv.len(), 2, "only `-c` and the runner stay in argv: {argv:?}");
        assert_eq!(argv[0], "-c");
        assert!(argv[1].starts_with("__mare_command=\"") && argv[1].len() < 1_000, "{}", argv[1]);
        h.shutdown().await;
    })
    .await
}

/// A shell that records its own argv, one argument per line, before running bash: a one-shot
/// script behind the environment transport leaves only the short runner there.
#[cfg(unix)]
fn recording_shell(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let argv_log = dir.join("argv.log");
    let fake = dir.join("recording-bash.sh");
    std::fs::write(
        &fake,
        format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexec /bin/bash \"$@\"\n", argv_log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    (fake, argv_log)
}

/// Discover a fake shell with a Windows argv budget (the Windows transport runs unmodified here).
#[cfg(unix)]
async fn stub_shell(h: &mare_host::Host, path: &std::path::Path, argv_limit: usize) {
    let ok: bool = eval(
        h,
        &format!(
            r#"mare.proc.shell = function()
                 return {{ path = {path:?}, args = {{ "-c" }}, kind = "bash", transport = "argv", argv_limit = {argv_limit} }}
               end
               return true"#,
            path = path.to_string_lossy()
        ),
    )
    .await;
    assert!(ok);
}

/// The recorded argv, one argument per line.
#[cfg(unix)]
fn argv_lines(log: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(log).unwrap().lines().map(ToOwned::to_owned).filter(|line| !line.is_empty()).collect()
}

/// #259: a prelude longer than the one-shot argv budget still initializes the persistent shell
/// (its init is written to the shell's stdin as text, never through the environment transport).
#[cfg(unix)]
#[tokio::test]
async fn a_long_prelude_initializes_the_persistent_shell() {
    local(async {
        let env = TestEnv::new().await;
        let prelude = format!("export MARE_LONG_PRELUDE=applied\n# {}\n", "x".repeat(9_000));
        let (fake, _) = recording_shell(&env.cwd);
        let h = env
            .host()
            .builtins(&["jobs"])
            .config(json!({ "plugins": { "tools": { "prelude": prelude } } }))
            .no_session()
            .build_exposed()
            .await;
        stub_shell(&h, &fake, 8192).await;
        // no workdir: the persistent shell applies the prelude once, at startup
        let r = call(
            &h,
            "bash",
            json!({ "command": "export MARE_PERSIST=kept; printf 'prelude=%s\\n' \"${MARE_LONG_PRELUDE-unset}\"" }),
        )
        .await;
        let out = text(&r);
        assert!(!out.contains("shell exited"), "the persistent shell must survive its init: {out}");
        assert!(out.contains("prelude=applied"), "the long prelude must apply: {out}");
        // it is the same shell: state from the previous command survives
        let r = call(&h, "bash", json!({ "command": "printf 'persist=%s\\n' \"${MARE_PERSIST-unset}\"" })).await;
        assert!(text(&r).contains("persist=kept"), "the persistent shell must be reused: {}", text(&r));
        h.shutdown().await;
    })
    .await
}

/// #259 on Windows: the discovered shells select the environment transport for a long script,
/// instead of putting it on a command line that CreateProcessW (or Cygwin's argv parsing) cannot
/// carry.
#[cfg(windows)]
#[tokio::test]
async fn long_one_shot_scripts_select_the_environment_transport_on_windows() {
    local(async {
        eprintln!("step: build host");
        let (_env, h) = windows_long_script_host(true).await;
        eprintln!("step: transport selection");
        let (bash_env, ps_env): (bool, bool) = eval(
            &h,
            r#"
            local long = string.rep('b', 40000)
            local sh = assert(mare.proc.shell())
            local _, _, env = mare.proc.shell_script(sh, "p='" .. long .. "'; printf '%s' \"${#p}\"")
            local ps = assert(mare.proc.powershell())
            local _, _, penv = mare.proc.shell_script(ps, "$p = '" .. long .. "'; Write-Output $p.Length")
            return (env and env.MARE_BASH_COMMAND_0 ~= nil) == true,
                   (penv and penv.MARE_POWERSHELL_COMMAND_0 ~= nil) == true
            "#,
        )
        .await;
        assert!(
            bash_env && ps_env,
            "the discovered shells must use the environment transport (bash={bash_env}, powershell={ps_env})"
        );
        h.shutdown().await;
    })
    .await
}

/// #259 on Windows: the Git Bash and PowerShell tools run a long script through the environment on
/// the jobs path (`workdir` forces a one-shot).
#[cfg(windows)]
#[tokio::test]
async fn long_one_shot_scripts_run_on_windows_jobs() {
    local(async {
        eprintln!("step: jobs host");
        let (_env, h) = windows_long_script_host(true).await;
        let cwd = _env.cwd.to_string_lossy().into_owned();
        eprintln!("step: bash jobs");
        // Trigger: a multi-line quoted script just over Cygwin's ~8 KiB argv cut
        let script = format!(
            "printf 'START\\n'; # {}\nprintf 'DONE\\n'\np='{}'; printf 'len=%s\\n' \"${{#p}}\"",
            "a ".repeat(4_500),
            "b".repeat(9_000)
        );
        let r = call_with_ctx(&h, "bash", json!({ "command": script, "workdir": cwd, "timeout_ms": 30000 }), ALLOW_CTX)
            .await;
        let out = text(&r);
        assert!(!r["is_error"].as_bool().unwrap_or(false), "{out}");
        assert!(
            out.contains("START") && out.contains("DONE") && out.contains("len=9000"),
            "bash must run the whole script: {out}"
        );
        // a plain 40,000-byte script is over CreateProcessW's limit before the fix; a quote-heavy
        // script stays under its raw budget but serializes past 32,767 units
        for (script, want) in [
            (format!("$p = '{}'; Write-Output $p.Length", "d".repeat(40_000)), "40000"),
            (format!("$p = '{}'; Write-Output $p.Length", "\\\"".repeat(11_000)), "22000"),
        ] {
            eprintln!("step: powershell jobs ({want})");
            let r = call_with_ctx(&h, "powershell", json!({ "command": script, "timeout_ms": 30000 }), ALLOW_CTX).await;
            let out = text(&r);
            assert!(!r["is_error"].as_bool().unwrap_or(false), "{out}");
            assert!(out.contains(want), "powershell must run the whole script: {out}");
        }
        h.shutdown().await;
    })
    .await
}

/// #259 on Windows: the direct paths (no jobs plugin) carry the same long Git Bash and PowerShell
/// scripts through the environment. A test of its own, so only one `TestEnv`/host exists at a time.
#[cfg(windows)]
#[tokio::test]
async fn long_one_shot_scripts_run_on_windows_direct() {
    local(async {
        eprintln!("step: direct host");
        let (_env, h) = windows_long_script_host(false).await;
        let cwd = _env.cwd.to_string_lossy().into_owned();
        eprintln!("step: bash direct");
        let script = format!(
            "printf 'START\\n'; # {}\nprintf 'DONE\\n'\np='{}'; printf 'len=%s\\n' \"${{#p}}\"",
            "a ".repeat(4_500),
            "b".repeat(9_000)
        );
        let r = call_with_ctx(&h, "bash", json!({ "command": script, "workdir": cwd, "timeout_ms": 30000 }), ALLOW_CTX)
            .await;
        let out = text(&r);
        assert!(!r["is_error"].as_bool().unwrap_or(false), "{out}");
        assert!(out.contains("DONE") && out.contains("len=9000"), "direct bash must run the whole script: {out}");
        eprintln!("step: powershell direct");
        let script = format!("$p = '{}'; Write-Output $p.Length", "e".repeat(40_000));
        let r = call_with_ctx(&h, "powershell", json!({ "command": script, "timeout_ms": 30000 }), ALLOW_CTX).await;
        let out = text(&r);
        assert!(!r["is_error"].as_bool().unwrap_or(false), "{out}");
        assert!(out.contains("40000"), "direct powershell must run the whole script: {out}");
        h.shutdown().await;
    })
    .await
}

/// #259 on Windows: the transport leaves stdin free, so a background script longer than the
/// command line still takes `job_write` input.
#[cfg(windows)]
#[tokio::test]
async fn long_one_shot_scripts_keep_stdin_on_windows() {
    local(async {
        eprintln!("step: build host");
        let (_env, h) = windows_long_script_host(true).await;
        let script = format!(
            "p='{}'\nprintf 'ready:%s\\n' \"${{#p}}\"\nIFS= read -r line; printf 'got:%s\\n' \"$line\"\n",
            "c".repeat(40_000)
        );
        eprintln!("step: background");
        let r = call_with_ctx(
            &h,
            "bash",
            json!({ "command": script, "run_in_background": true, "stdin": true }),
            ALLOW_CTX,
        )
        .await;
        let id = r["details"]["job_id"].as_str().unwrap_or_default().to_string();
        assert!(!id.is_empty(), "expected a background job: {r}");
        let out = text(
            &call_with_ctx(
                &h,
                "job_output",
                json!({ "job_id": id, "until": "ready:", "timeout_ms": 30000 }),
                ALLOW_CTX,
            )
            .await,
        );
        assert!(out.contains("ready:40000"), "{out}");
        eprintln!("step: write stdin");
        let out = text(
            &call_with_ctx(
                &h,
                "job_write",
                json!({ "job_id": id, "input": "hello\r\n", "timeout_ms": 30000 }),
                ALLOW_CTX,
            )
            .await,
        );
        assert!(out.contains("got:hello"), "interactive stdin must reach the command: {out}");
        // never leave a job for shutdown to wait on
        let _ = call_with_ctx(&h, "job_kill", json!({ "job_id": id }), ALLOW_CTX).await;
        h.shutdown().await;
    })
    .await
}

/// The Windows default tier asks before shell commands, and these tests have no approval UI.
#[cfg(windows)]
const ALLOW_CTX: &str = r#"{ approve = function() return { decision = "allow" } end }"#;

/// #259: a Windows host with the `jobs` plugin optional and the `powershell` tool enabled.
#[cfg(windows)]
async fn windows_long_script_host(jobs: bool) -> (TestEnv, std::sync::Arc<mare_host::Host>) {
    let env = TestEnv::new().await;
    let mut b = env.host().config(json!({ "plugins": { "tools": { "powershell": true } } })).no_session();
    if jobs {
        b = b.builtins(&["jobs"]);
    }
    let h = b.build_exposed().await;
    (env, h)
}

#[cfg(unix)]
#[tokio::test]
async fn repro_301_tools_non_login_shell_config_fresh_and_persistent() {
    local(async {
        let env = TestEnv::new().await;
        for session_mode in ["fresh", "persistent"] {
            let h = env
                .host()
                .no_session()
                .config(json!({
                    "plugins": {
                        "tools": {
                            "shell_session": session_mode,
                            "shell_login": false
                        }
                    }
                }))
                .build()
                .await;
            expose(&h);
            let sh_args: Vec<String> = eval(&h, "return T:shell().args").await;
            assert_eq!(sh_args, vec!["-c".to_string()], "mode={session_mode} expected non-login -c");
            let r = call(
                &h,
                "bash",
                json!({
                    "command": "if [ -n \"${ZSH_VERSION:-}\" ]; then [[ -o login ]] && echo LOGIN || echo NONLOGIN; else shopt -q login_shell && echo LOGIN || echo NONLOGIN; fi"
                }),
            )
            .await;
            assert_eq!(r["is_error"], false, "mode={session_mode}: {r}");
            let out = r["details"]["output"].as_str().unwrap_or("").trim();
            assert_eq!(out, "NONLOGIN", "mode={session_mode} must run non-login shell: {r}");
            h.shutdown().await;
        }
    })
    .await
}

/// Regression for #787: bash output truncation footer must count only the command's own output
/// lines, never mare's appended `[full output ...]` / `[Command finished ...]` notes.
#[cfg(unix)]
#[tokio::test]
async fn bash_truncation_line_count_excludes_mare_notes() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let r = call(&h, "bash", json!({ "command": "seq 1 8000" })).await;
        assert!(r["is_error"] != true, "{r}");
        let t = text(&r);
        assert!(
            t.contains("showing lines 1-1000 and 7001-8000 of 8000"),
            "truncation footer must count only 8000 command lines, got:\n{t}"
        );
        assert!(t.contains("full output (8000 lines in memory"), "full output note should match 8000 lines:\n{t}");
        assert!(!t.contains("of 8001") && !t.contains("of 8002"), "footer counted note lines:\n{t}");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
fn read_live_bash_spills(spill_dir: &std::path::Path) -> Vec<(std::path::PathBuf, String)> {
    let mut out = Vec::new();
    if spill_dir.exists() {
        for entry in std::fs::read_dir(spill_dir).unwrap() {
            let p = entry.unwrap().path();
            if p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("bash-") && n.ends_with(".log")) {
                let body = std::fs::read_to_string(&p).unwrap_or_default();
                out.push((p, body));
            }
        }
    }
    if let Some(results_dir) = spill_dir.parent().map(|s| s.join("spill-results"))
        && results_dir.exists()
    {
        for owner_entry in std::fs::read_dir(results_dir).unwrap() {
            let owner_path = owner_entry.unwrap().path();
            if !owner_path.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(owner_path).unwrap() {
                let p = entry.unwrap().path();
                if p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with("-bash.txt")) {
                    let body = std::fs::read_to_string(&p).unwrap_or_default();
                    out.push((p, body));
                }
            }
        }
    }
    out
}

/// Regression for #787: live on-disk spill files BEFORE shutdown must never contain registered
/// secrets, including secrets split across two reads, across (a) persistent shell, (b) fresh
/// shell (`mare.proc.run`), and (c) background jobs (`mare.proc.start`).
#[cfg(unix)]
#[tokio::test]
async fn bash_live_spill_files_project_split_secrets_before_shutdown() {
    // (a) Persistent shell with secret split across two reads.
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["secrets"])
            .no_session()
            .build()
            .await;
        expose(&h);
        let secret = "RAW_SECRET_PERSIST_SPLIT_787_ABC";
        let reference: String = eval(
            &h,
            &format!("_G.KEEP_787_A = assert(mare.projection.register({secret:?})); return _G.KEEP_787_A.reference"),
        )
        .await;

        let r = call(
            &h,
            "bash",
            json!({
                "command": "printf '%0200d\\n' 0; sleep 0.2; printf 'RAW_SECRET_PERSIST_'; sleep 0.2; printf 'SPLIT_787_ABC\\n'; head -c 1100000 /dev/zero | tr '\\0' 'p'; echo"
            }),
        )
        .await;
        assert!(r["is_error"] != true, "{r}");
        let spills = read_live_bash_spills(&env.home.path().join("state/spill"));
        assert!(!spills.is_empty(), "expected live spill file before shutdown");
        let combined: String = spills.iter().map(|(_, b)| b.as_str()).collect::<Vec<_>>().join("\n");
        assert!(!combined.contains(secret), "live persistent spill leaked raw secret: {combined}");
        assert!(combined.contains(&reference), "live persistent spill missing projected ref {reference}: {combined}");
        h.shutdown().await;
    })
    .await;

    // (b) Fresh shell (`bash_direct` -> `mare.proc.run`) with secret split across two reads.
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&[]).no_session().build().await;
        expose(&h);
        let secret = "RAW_SECRET_FRESH_SPLIT_787_DEF";
        let reference: String = eval(
            &h,
            &format!("_G.KEEP_787_B = assert(mare.projection.register({secret:?})); return _G.KEEP_787_B.reference"),
        )
        .await;

        let r = call(
            &h,
            "bash",
            json!({
                "command": "printf 'RAW_SECRET_FRESH_'; sleep 0.2; printf 'SPLIT_787_DEF\\n'; for i in $(seq 1 6000); do echo \"fresh-$i\"; done"
            }),
        )
        .await;
        assert!(r["is_error"] != true, "{r}");
        let spills = read_live_bash_spills(&env.home.path().join("state/spill"));
        assert!(!spills.is_empty(), "expected live fresh-shell spill file before shutdown");
        let combined: String = spills.iter().map(|(_, b)| b.as_str()).collect::<Vec<_>>().join("\n");
        assert!(!combined.contains(secret), "live fresh-shell spill leaked raw secret: {combined}");
        assert!(combined.contains(&reference), "live fresh-shell spill missing projected ref {reference}: {combined}");
        h.shutdown().await;
    })
    .await;

    // (c) Background job (`bash_job` -> `mare.proc.start`) checked live while still running.
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["jobs", "secrets"]).no_session().build().await;
        expose(&h);
        let secret = "RAW_SECRET_BG_SPLIT_787_GHI";
        let reference: String = eval(
            &h,
            &format!("_G.KEEP_787_C = assert(mare.projection.register({secret:?})); return _G.KEEP_787_C.reference"),
        )
        .await;

        let r = call(
            &h,
            "bash",
            json!({
                "command": "printf 'RAW_SECRET_BG_'; sleep 0.2; printf 'SPLIT_787_GHI\\n'; printf '%0128d READY_BG_787\\n' 0; sleep 30",
                "run_in_background": true
            }),
        )
        .await;
        assert!(r["is_error"] != true, "{r}");
        let job_id = r["details"]["job_id"].as_str().expect("job_id").to_string();

        wait_until(WAIT_SECS, "background job output reaches READY_BG_787", || {
            let hc = h.clone();
            let jid = job_id.clone();
            async move {
                let out = call(&hc, "job_output", json!({ "job_id": jid })).await;
                text(&out).contains("READY_BG_787")
            }
        })
        .await;

        let spills = read_live_bash_spills(&env.home.path().join("state/spill"));
        assert!(!spills.is_empty(), "expected live background-job spill file before shutdown");
        let combined: String = spills.iter().map(|(_, b)| b.as_str()).collect::<Vec<_>>().join("\n");
        assert!(!combined.contains(secret), "live background-job spill leaked raw secret: {combined}");
        assert!(combined.contains(&reference), "live background-job spill missing projected ref {reference}: {combined}");

        let _ = call(&h, "job_kill", json!({ "job_id": job_id })).await;
        h.shutdown().await;
    })
    .await;
}

/// Regression: uncoded tool errors in `pipeline.lua` must project restored secrets before
/// emitting `mare.log("debug", ...)` (`MARE_LOG=debug`), and fall back to a fixed diagnostic
/// when projection itself fails.
#[cfg(unix)]
#[tokio::test]
async fn pipeline_debug_log_redacts_restored_secrets_on_uncoded_tool_error() {
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::EnvFilter;

    let secret = "RESTORED_SECRET_PIPELINE_LOG_XYZ_787";
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("err-probe.lua"),
        format!(
            r#"
return {{
    name = "err-probe",
    inject = {{ "tools", "policy" }},
    apply = function(ctx)
        local lease = mare.projection.register({secret:?})
        ctx:effect(function() return function() lease:close() end end)
        ctx.policy:voter("tool/approval", function() return {{ decision = "ask", reason = "confirm protected arg" }} end)
        ctx.tools:register("err_probe", {{
            description = "throws uncoded error containing restored secret",
            side_effect = "read",
            sensitive_inputs = {{ "secret" }},
            parameters = {{
                type = "object",
                properties = {{ secret = {{ type = "string" }} }},
                required = {{ "secret" }},
            }},
            execute = function(args)
                error("uncoded failure with " .. tostring(args.secret), 0)
            end,
        }})
    end,
}}
"#
        ),
    )
    .unwrap();
    let script = json!([
        { "tool_calls": [{ "name": "err_probe", "arguments": { "secret": secret } }] },
        { "text": "done" }
    ]);
    std::fs::write(
        home.path().join("config/init.lua"),
        format!("mare.setup {{ plugins = {{ ['provider-faux'] = {{ script_json = [=[{script}]=] }} }} }}"),
    )
    .unwrap();

    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--permission", "read-only", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_LOG", "debug")
        .env_remove("MARE_FAUX_SCRIPT")
        .current_dir(home.path())
        .stderr(Stdio::null());
    let mut rpc = crate::common::rpc::RpcClient::spawn_cmd(&mut cmd);
    let init =
        rpc.call_raw("initialize", json!({"protocol_version": "3.0", "capabilities": { "approvals": true }}), |_| {
            panic!("unexpected approval during initialize")
        });
    let sid = init["result"]["session"]["session_id"].as_str().expect("session_id").to_string();
    let mut approvals = 0usize;
    let start = rpc.call_raw("agent.prompt", json!({ "session_id": sid, "input": "trigger err_probe" }), |req| {
        assert_eq!(req["method"], "approval.request", "{req}");
        approvals += 1;
        json!({ "decision": "allow" })
    });
    assert!(start.get("error").is_none(), "{start}");
    let wait = rpc.call_raw("agent.wait", json!({ "session_id": sid, "turn_id": start["result"]["turn_id"] }), |req| {
        assert_eq!(req["method"], "approval.request", "{req}");
        approvals += 1;
        json!({ "decision": "allow" })
    });
    assert!(wait.get("error").is_none(), "{wait}");
    let log = std::fs::read_to_string(home.path().join("state/log/mare.log"))
        .expect("expected MARE_LOG=debug to write state/log/mare.log");
    assert_eq!(approvals, 1, "expected one human approval for protected arg; wait={wait}\nlog:\n{log}");
    let shutdown = rpc.call_raw("shutdown", json!({}), |_| json!(null));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    rpc.wait_exit();

    assert!(log.contains("tool execute failed"), "expected tool execute failed debug log:\n{log}");
    assert!(!log.contains(secret), "MARE_LOG=debug leaked restored secret on uncoded error:\n{log}");
    assert!(log.contains("[[mare-value:"), "expected projected reference in debug log:\n{log}");

    // Also verify the fixed non-sensitive fallback when `mare.projection.project` fails.
    #[derive(Clone, Default)]
    struct BufWriter(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufWriter {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let buf = BufWriter::default();
        let sub = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::new("debug"))
            .with_ansi(false)
            .with_writer(buf.clone())
            .finish();
        {
            let _guard = tracing::subscriber::set_default(sub);
            eval::<()>(
                &h,
                r#"
                local tools = C.cordis:get("tools")
                tools:register("fail_proj_probe", {
                    description = "uncoded error with broken projector",
                    side_effect = "read",
                    parameters = { type = "object", properties = {} },
                    execute = function()
                        error("FALLBACK_SECRET_SHOULD_NOT_LOG", 0)
                    end,
                })
                local orig = mare.projection.project
                mare.projection.project = function(v, opts)
                    if type(v) == "string" and v:find("tool execute failed", 1, true) then
                        error("forced projection failure")
                    end
                    return orig(v, opts)
                end
                local r = tools:execute({ id = "fp1", name = "fail_proj_probe", arguments = {} }, { on_state = function() return true end })
                mare.projection.project = orig
                assert(r.is_error == true)
                "#,
            )
            .await;
        }
        let captured = String::from_utf8_lossy(&buf.0.lock().unwrap()).into_owned();
        assert!(
            captured.contains("diagnostic suppressed: projection failed"),
            "expected fixed fallback diagnostic on projection error:\n{captured}"
        );
        assert!(
            !captured.contains("FALLBACK_SECRET_SHOULD_NOT_LOG"),
            "fallback debug log leaked raw error text:\n{captured}"
        );
        h.shutdown().await;
    })
    .await;
}

/// Regression: when `mare.projection.stream` is unavailable, persistent bash must suppress the
/// spill file rather than falling back to per-chunk `project_text` or advertising `"full output"`.
#[cfg(unix)]
#[tokio::test]
async fn bash_persistent_spill_suppressed_when_projection_stream_missing() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["secrets"])
            .no_session()
            .build()
            .await;
        expose(&h);
        let secret = "RAW_SECRET_NO_STREAM_W8";
        eval::<()>(
            &h,
            &format!(
                "_G.KEEP_W8_NO_STREAM = assert(mare.projection.register({secret:?})); mare.projection.stream = nil"
            ),
        )
        .await;

        let r = call(
            &h,
            "bash",
            json!({
                "command": "printf 'RAW_SECRET_NO_'; printf 'STREAM_W8\\n'; head -c 1100000 /dev/zero | tr '\\0' 'p'; echo"
            }),
        )
        .await;
        assert!(r["is_error"] != true, "{r}");
        let t = text(&r);
        assert!(!t.contains("full output"), "suppressed spill must never advertise full output:\n{t}");
        assert!(!t.contains(secret), "result text leaked raw secret:\n{t}");
        let spills = read_live_bash_spills(&env.home.path().join("state/spill"));
        assert!(spills.is_empty(), "spill file must be suppressed when mare.projection.stream is missing: {spills:?}");
        h.shutdown().await;
    })
    .await;
}

/// Regression: if streaming projection fails mid-run (e.g. registry revision changes), the
/// partial spill file must not be advertised as `"full output"` and must not leak raw secrets.
#[cfg(unix)]
#[tokio::test]
async fn bash_persistent_midrun_projection_failure_not_advertised_as_full_output() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["secrets"])
            .no_session()
            .build()
            .await;
        expose(&h);
        let secret1 = "RAW_SECRET_MIDRUN_1_W8";
        let secret2 = "RAW_SECRET_MIDRUN_2_W8";
        eval::<()>(
            &h,
            &format!(
                r#"
                _G.KEEP_W8_MID_1 = assert(mare.projection.register({secret1:?}))
                local orig_spill_write = mare.proc.spill_write
                local bumped = false
                mare.proc.spill_write = function(prefix, path, chunk, append)
                    if not bumped then
                        bumped = true
                        _G.KEEP_W8_MID_2 = assert(mare.projection.register({secret2:?}))
                    end
                    return orig_spill_write(prefix, path, chunk, append)
                end
                "#
            ),
        )
        .await;

        let r = call(
            &h,
            "bash",
            json!({
                "command": "printf 'RAW_SECRET_MIDRUN_'; printf '1_W8\\n'; head -c 1100000 /dev/zero | tr '\\0' 'a'; echo; sleep 0.2; printf 'RAW_SECRET_MIDRUN_'; printf '2_W8\\n'; head -c 1100000 /dev/zero | tr '\\0' 'b'; echo"
            }),
        )
        .await;
        assert!(r["is_error"] != true, "{r}");
        let t = text(&r);
        assert!(!t.contains("full output"), "incomplete spill must not advertise full output:\n{t}");
        assert!(t.contains("incomplete") || t.contains("partial output"), "expected partial/incomplete notice:\n{t}");
        let spills = read_live_bash_spills(&env.home.path().join("state/spill"));
        let combined: String = spills.iter().map(|(_, b)| b.as_str()).collect::<Vec<_>>().join("\n");
        assert!(!combined.contains(secret1), "partial spill leaked secret1: {combined}");
        assert!(!combined.contains(secret2), "partial spill leaked secret2: {combined}");
        h.shutdown().await;
    })
    .await;
}

/// Regression: output above the display limit (`max_lines`/`max_bytes`) but below the accumulator
/// spill cap (1 MiB) when both `mare.projection.stream` and
/// `mare.projection.project` are unavailable must suppress the spill file, write zero spill files
/// to disk, and never advertise `"full output"`.
#[cfg(unix)]
#[tokio::test]
async fn bash_persistent_below_acc_cap_spill_suppressed_when_projection_missing() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["secrets"])
            .no_session()
            .config(json!({ "plugins": { "tools": { "max_lines": 20 } } }))
            .build()
            .await;
        expose(&h);
        let secret = "RAW_SECRET_NO_PROJ_W9";
        eval::<()>(
            &h,
            &format!(
                r#"
                _G.KEEP_W9_NO_PROJ = assert(mare.projection.register({secret:?}))
                mare.projection.stream = nil
                local orig_project = mare.projection.project
                mare.projection.project = function(v, opts)
                    if type(v) == "string" and opts and opts.preserve_invalid then
                        error("forced scalar projection failure")
                    end
                    return orig_project(v, opts)
                end
                "#
            ),
        )
        .await;

        let r = call(
            &h,
            "bash",
            json!({
                "command": "printf 'RAW_SECRET_NO_'; printf 'PROJ_W9\\n'; for i in $(seq 1 40); do echo \"line-$i\"; done"
            }),
        )
        .await;
        assert!(r["is_error"] != true, "{r}");
        let t = text(&r);
        assert!(!t.contains("full output"), "suppressed spill must never advertise full output:\n{t}");
        assert!(!t.contains(secret), "result text leaked raw secret:\n{t}");
        let spills = read_live_bash_spills(&env.home.path().join("state/spill"));
        assert!(spills.is_empty(), "spill file must be suppressed when projection APIs are unavailable: {spills:?}");
        h.shutdown().await;
    })
    .await;
}

/// Regression: native `mare.proc.spill_write` failure (both streaming append and post-run spill
/// write) must never advertise `"full output"`.
#[cfg(unix)]
#[tokio::test]
async fn bash_persistent_native_spill_write_failure_not_advertised_as_full_output() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["secrets"])
            .no_session()
            .config(json!({ "plugins": { "tools": { "max_lines": 20 } } }))
            .build()
            .await;
        expose(&h);
        let secret = "RAW_SECRET_WRITE_FAIL_W9";
        eval::<()>(
            &h,
            &format!(
                r#"
                _G.KEEP_W9_WRITE_FAIL = assert(mare.projection.register({secret:?}))
                local orig_spill_write = mare.proc.spill_write
                local writes = 0
                mare.proc.spill_write = function(prefix, path, chunk, append)
                    writes = writes + 1
                    if writes >= 2 then
                        error("simulated disk full")
                    end
                    return orig_spill_write(prefix, path, chunk, append)
                end
                "#
            ),
        )
        .await;

        // Streaming append failure in accumulator `write_spill`.
        let r_stream = call(
            &h,
            "bash",
            json!({
                "command": "printf 'RAW_SECRET_WRITE_'; printf 'FAIL_W9\\n'; head -c 1100000 /dev/zero | tr '\\0' 'a'; echo; sleep 0.1; head -c 1100000 /dev/zero | tr '\\0' 'b'; echo"
            }),
        )
        .await;
        assert!(r_stream["is_error"] != true, "{r_stream}");
        let t_stream = text(&r_stream);
        assert!(!t_stream.contains("full output"), "failed streaming spill_write advertised full output:\n{t_stream}");
        assert!(
            t_stream.contains("partial output") || t_stream.contains("incomplete"),
            "expected partial/incomplete notice after append failure:\n{t_stream}"
        );
        let spills = read_live_bash_spills(&env.home.path().join("state/spill"));
        let combined: String = spills.iter().map(|(_, b)| b.as_str()).collect::<Vec<_>>().join("\n");
        assert!(!combined.contains(secret), "partial spill leaked secret: {combined}");

        // Post-run `spill_write` failure in `bash_run.lua` (output strictly above max_lines and
        // strictly below 1 MiB so the accumulator never opens a streaming spill).
        eval::<()>(
            &h,
            r#"
            _G.POST_RUN_SPILL_ATTEMPTS = 0
            mare.proc.spill_write = function()
                _G.POST_RUN_SPILL_ATTEMPTS = _G.POST_RUN_SPILL_ATTEMPTS + 1
                error("simulated disk full on single write")
            end
            "#,
        )
        .await;
        let r_single = call(
            &h,
            "bash",
            json!({
                "command": "for i in $(seq 1 25); do echo \"short-$i\"; done"
            }),
        )
        .await;
        assert!(r_single["is_error"] != true, "{r_single}");
        let post_run_attempts: usize = eval(&h, "return _G.POST_RUN_SPILL_ATTEMPTS").await;
        assert_eq!(post_run_attempts, 1, "post-run spill_write must be attempted exactly once");
        let t_single = text(&r_single);
        assert!(!t_single.contains("full output"), "failed post-run spill_write advertised full output:\n{t_single}");
        assert!(
            t_single.contains("writing the spill file failed"),
            "expected post-run spill failure notice:\n{t_single}"
        );
        h.shutdown().await;
    })
    .await;
}

/// Regression: an open spill file (`background_left` in `bash_direct`, or async job cancellation
/// in `bash_job`) must report that the spill file is still open while finishing, rather than
/// claiming streaming projection failed or advertising `"full output"`.
#[cfg(unix)]
#[tokio::test]
async fn bash_unfinished_spill_reports_open_spill_instead_of_projection_failure() {
    local(async {
        let env1 = TestEnv::new().await;
        let h1 = env1
            .host()
            .config(json!({
                "plugins": {
                    "jobs": { "enabled": false },
                    "tools": { "shell_session": "fresh", "max_lines": 5 }
                }
            }))
            .no_session()
            .build()
            .await;
        expose(&h1);
        let direct_text: String = eval(
            &h1,
            r#"
            local res = T:execute({
                id = "unfinished-direct",
                name = "bash",
                arguments = {
                    command = "sleep 0.5 & for i in $(seq 1 20); do echo \"direct-$i\"; done; exit",
                    timeout_ms = 5000,
                },
            }, {})
            return tostring(res.content or "")
            "#,
        )
        .await;
        assert!(
            direct_text.contains("spill file is still open while command finishes"),
            "expected open-spill notice for bash_direct background_left:\n{direct_text}"
        );
        assert!(
            !direct_text.contains("streaming projection failed"),
            "unfinished direct spill must not claim projection failed:\n{direct_text}"
        );
        assert!(
            !direct_text.contains("full output"),
            "unfinished direct spill must not advertise full output:\n{direct_text}"
        );
        h1.shutdown().await;
        drop(env1);

        let env2 = TestEnv::new().await;
        let h2 = env2
            .host()
            .builtins(&["jobs"])
            .config(json!({
                "plugins": {
                    "tools": { "shell_session": "fresh", "max_lines": 5 }
                }
            }))
            .no_session()
            .build()
            .await;
        expose(&h2);
        let cancel_text: String = eval(
            &h2,
            r#"
            local cancel = mare.task.token()
            local cancelled = false
            local res = T:execute({
                id = "unfinished-cancel",
                name = "bash",
                arguments = {
                    command = "for i in $(seq 1 20); do echo \"job-$i\"; done; echo READY_TO_CANCEL; sleep 10",
                    timeout_ms = 5000,
                },
            }, {
                cancel = cancel,
                on_update = function(partial)
                    if not cancelled and type(partial) == "table" and tostring(partial.output or ""):find("READY_TO_CANCEL", 1, true) then
                        cancelled = true
                        cancel:cancel()
                    end
                end,
            })
            return tostring(res.content or "")
            "#,
        )
        .await;
        assert!(
            cancel_text.contains("[command aborted]"),
            "expected aborted note for cancelled job:\n{cancel_text}"
        );
        assert!(
            cancel_text.contains("spill file is still open while command finishes"),
            "expected open-spill notice for cancelled job:\n{cancel_text}"
        );
        assert!(
            !cancel_text.contains("streaming projection failed"),
            "cancelled job spill must not claim projection failed:\n{cancel_text}"
        );
        assert!(
            !cancel_text.contains("full output"),
            "cancelled job spill must not advertise full output:\n{cancel_text}"
        );
        h2.shutdown().await;
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn bash_details_output_is_bounded_even_when_fitting_read_buffer() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        // 200 KB fits within default 1 MB `bash_read_bytes` (so buffer `dropped == 0`), yet
        // `details.output` must still be capped near `max_bytes` (~50 KB) instead of 200 KB (#833).
        let r = call(&h, "bash", json!({ "command": "head -c 200000 /dev/zero | tr '\\0' 'x'" })).await;
        assert!(r["is_error"] != true, "{r}");
        let out = r["details"]["output"].as_str().unwrap_or("");
        assert!(out.len() < 60_000, "expected bash details.output to be bounded below 60KB, got {} bytes", out.len());
        h.shutdown().await;
    })
    .await;
}

/// Regression for #1010: live `bash` `tool_output` deltas must not start with a stray leading
/// newline, must not split lines by withholding 32 trailing END-marker bytes, and must not emit
/// empty deltas while idle.
#[cfg(unix)]
#[tokio::test]
async fn bash_live_tool_output_deltas_stream_lines_cleanly_without_stray_newline_or_empty_deltas() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([
                {
                    "tool_calls": [{
                        "id": "tc-stream-1010",
                        "name": "bash",
                        "arguments": { "command": "for i in 1 2 3 4 5 6; do echo line-$i; sleep 0.25; done" }
                    }]
                },
                { "text": "done" }
            ]))
            .no_session()
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"
            DELTAS = {}
            C.cordis:on("item/delta", function(ev)
                if type(ev) == "table" and ev.kind == "tool_output" then
                    DELTAS[#DELTAS + 1] = {
                        delta = tostring(ev.delta or ""),
                        offset = tonumber(ev.offset or -1),
                        output = type(ev.partial) == "table" and ev.partial.output or nil,
                    }
                end
            end)
            "#,
        )
        .await;
        let reply = h.prompt("stream bash lines", json!({})).await.unwrap();
        assert_eq!(reply["text"], "done");
        let deltas_json: String = eval(&h, "return mare.json.encode(DELTAS)").await;
        let deltas: Vec<serde_json::Value> = serde_json::from_str(&deltas_json).unwrap();
        assert!(
            deltas.len() >= 3,
            "expected progressive live tool_output deltas across 6 sleeping lines, got: {deltas:?}"
        );
        let mut combined = String::new();
        for d in &deltas {
            let chunk = d["delta"].as_str().unwrap_or("");
            assert!(!chunk.is_empty(), "empty tool_output delta emitted: {d:?}");
            assert!(!chunk.starts_with('\n'), "stray leading newline in delta: {d:?}");
            combined.push_str(chunk);
        }
        assert_eq!(
            combined, "line-1\nline-2\nline-3\nline-4\nline-5\nline-6\n",
            "live tool_output deltas must stream all 6 lines completely: {deltas:?}"
        );
        h.shutdown().await;
    })
    .await;
}

/// Regression for #1049: `persist_bash_spill` must finalize large valid UTF-8 bash spills via Rust
/// without loading the whole file into Lua VM (`mare.fs.read`), and must preserve the raw
/// `spill/bash-*.log` fallback on non-UTF-8 or oversized fallback reads.
#[cfg(unix)]
#[tokio::test]
async fn bash_spill_finalization_avoids_unbounded_lua_read_and_preserves_raw_fallback() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["spill"]).build().await;
        expose(&h);

        // 1. Oversized valid UTF-8 bash output (~10 MiB) must finalize into `spill-results/`
        //    without failing or calling `mare.fs.read` on the spill file.
        let (finalized_path, read_called): (String, bool) = eval(
            &h,
            r#"
            local raw_read = mare.fs.read
            local spill_read_called = false
            mare.fs.read = function(p, opts)
                if type(p) == "string" and p:find("/spill/bash%-") then
                    spill_read_called = true
                end
                return raw_read(p, opts)
            end
            local res = T:execute({
                id = "bash-1049-big",
                name = "bash",
                arguments = {
                    command = "python3 -c 'print(\"x\" * (10 * 1024 * 1024))' 2>/dev/null || head -c 10485760 /dev/zero | tr '\\0' 'x'",
                },
            }, { on_state = function() return true end })
            mare.fs.read = raw_read
            assert(res.is_error ~= true, tostring(res.content))
            local p = tostring(res.content or ""):match("%[full output[^:]*: ([^%]]+)%]")
            assert(p, "expected [full output: ...] path in content: " .. tostring(res.content))
            return p, spill_read_called
            "#,
        )
        .await;
        assert!(!read_called, "persist_bash_spill must not read full bash spill into Lua VM");
        assert!(
            std::path::Path::new(&finalized_path).starts_with(env.home.path().join("state/spill-results")),
            "expected finalized path in state/spill-results, got {finalized_path}"
        );
        assert!(std::path::Path::new(&finalized_path).exists());

        // 2. Non-UTF-8 `spill/bash-*.log` passed through `bash_output.bash_result` must preserve
        //    the raw path fallback on disk rather than deleting or failing.
        let raw_non_utf8_path: String = eval(
            &h,
            r#"
            local p = mare.paths.state .. "/spill/bash-1049-nonutf8.log"
            mare.proc.spill_write("bash", p, string.rep("\255\254", 40000), false)
            local D = {
                cfg = { max_lines = 5, max_bytes = 1024, max_line_chars = 500 },
                svc = { session = C.cordis:get("session"), spill = C.cordis:get("spill") },
                pipeline = { coded_failure = function(e) return { content = tostring(e), is_error = true } end },
            }
            local bo = require("tools.bash_output")(D)
            local res = bo.bash_result({ command = "cat bin" }, { out = "x", dropped = 80000, code = 0 }, p)
            local got = tostring(res.output_trailer or ""):match("%[full output[^:]*: ([^%]]+)%]")
            assert(got, "expected raw fallback path in trailer: " .. tostring(res.output_trailer))
            return got
            "#,
        )
        .await;
        assert!(
            std::path::Path::new(&raw_non_utf8_path).starts_with(env.home.path().join("state/spill")),
            "expected raw spill path fallback for non-UTF-8 output, got {raw_non_utf8_path}"
        );
        assert!(
            std::path::Path::new(&raw_non_utf8_path).exists(),
            "raw non-UTF-8 spill file must remain on disk: {raw_non_utf8_path}"
        );

        h.shutdown().await;
    })
    .await;
}
