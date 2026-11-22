//! Built-in `bash` persistent shell and `command` tool tests.

use super::host;
#[cfg(unix)]
use super::{call, text};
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

/// The full-output file of a long command is paged back with `read` (agent-loop corpus P0 #6;
/// kimi-code agent-core-v2 toolExecutor.test.ts:1209, :1620; deepseek-harness
/// packages/spill/spill-policy/tests/spill-policy.spec.ts:262): offset/limit pages put together
/// give the command's output line for line, and no page is itself cut and spilled again (no
/// read → spill → read loop).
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

/// SPEC §8.1 "命令在等输入": stdin is empty (a reader gets EOF, the shell's control channel is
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
        let h = env
            .host()
            .builtins(&["jobs"])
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
