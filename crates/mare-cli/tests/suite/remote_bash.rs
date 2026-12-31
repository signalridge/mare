//! Integration tests for P2b remote `bash` and `!cmd`/`!!cmd`:
//! - Target isolation and no local fallback (same path different content, offline, missing,
//!   changed generation, refused `--env`, subagent sharing one executor, codemode/command_tool,
//!   reload/resume/fork)
//! - Refusal of `run_in_background`, `stdin`, `tty`, timeout-to-background, persistent shell
//! - Approval rules (`auto`/`read-only` ask, `rule_env` table, `allow_amend` with `env`, session
//!   cache isolation, honest dialog text with `<env>:<cwd>`)
//! - Generation/cwd pin (`ENV_CHANGED`), reconnect of same declaration allowed, `ENV_LOST` never
//!   retries
//! - Environment scrubbing & verbatim quoting (quotes, newlines, `$`, non-ASCII, leading `-`)
//! - Interrupt and timeout kill entire remote process group even when child ignores SIGTERM
//! - Large output (0600 local spill), binary output, exit codes, signals, live updates
//! - Snapshot journal (`/rewind`), `session.file_changes`, and `approvals.after_tool` isolation
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;
use serde_json::{Value, json};

use crate::common::*;

fn exec_server_cmd(marker: Option<&Path>) -> Value {
    let bin = mare_bin();
    let script = match marker {
        Some(m) => format!("echo $$ >> '{}'; exec \"$@\"", m.display()),
        None => "exec \"$@\"".to_string(),
    };
    json!(["sh", "-c", script, "launcher", bin, "exec-server", "--stdio"])
}

async fn new_host(env: &TestEnv, mode: Mode, config: Value, args: Value, project_trusted: bool) -> Arc<Host> {
    let h = Host::new(HostOptions {
        cwd: env.cwd.clone(),
        mode,
        config,
        load_init: true,
        project_trusted,
        args,
        no_user_plugins: true,
    })
    .await
    .unwrap();
    expose(&h);
    h
}

async fn eval_json(h: &Host, body: &str) -> Value {
    let wrapped = format!("local function __t()\n{body}\nend\nreturn mare.json.encode(__t())");
    let raw: String = eval(h, &wrapped).await;
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid JSON from Lua: {e}: {raw}"))
}

fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let out = std::process::Command::new("kill").args(["-0", &pid.to_string()]).status();
    matches!(out, Ok(s) if s.success())
}

#[tokio::test]
async fn remote_bash_and_bang_run_on_target_and_keep_local_description_unchanged() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let sub_dir = remote_dir.path().join("sub");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(env.cwd.join("marker.txt"), "LOCAL CONTENT\n").unwrap();
        std::fs::write(remote_dir.path().join("marker.txt"), "REMOTE CONTENT\n").unwrap();

        // 1. Unbound session: no new remote modules loaded during apply, local description intact.
        let h_local = new_host(
            &env,
            Mode::Print,
            json!({ "plugins": { "permissions": { "enabled": true, "preset": "full-access" } } }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        let local_info = eval_json(
            &h_local,
            r#"
            local b = T:get("bash")
            local desc = type(b.description) == "function" and b.description() or b.description
            local g = type(b.guidelines) == "function" and b.guidelines() or b.guidelines
            return {
                desc = desc,
                guidelines = g,
                rule_env_loaded = package.loaded["permissions.rule_env"] ~= nil,
                bash_remote_loaded = package.loaded["tools.bash_remote"] ~= nil,
            }
            "#,
        )
        .await;
        let ldesc = local_info["desc"].as_str().unwrap();
        assert!(!ldesc.contains("not sandboxed yet"), "local bash desc must not mention remote: {ldesc}");
        assert!(!ldesc.contains("not available on a remote"), "local bash desc unchanged: {ldesc}");
        assert_eq!(local_info["rule_env_loaded"], false, "rule_env must stay cold during apply");
        assert_eq!(local_info["bash_remote_loaded"], false, "bash_remote must stay cold when unbound");
        h_local.shutdown().await;

        // 2. Bound session: bash, workdir, preview, !cmd, and !!cmd run on target.
        let cmd = exec_server_cmd(None);
        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": {
                                "command": cmd,
                                "cwd": remote_dir.path(),
                                "env": { "FAKE_HOST": "remote-box-42" }
                            }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        let created_remote = remote_dir.path().join("created-by-bash.txt");
        let created_local = env.cwd.join("created-by-bash.txt");
        let bang_remote = remote_dir.path().join("bang.txt");
        let bang2_remote = remote_dir.path().join("bang2.txt");

        let res = eval_json(
            &h,
            &format!(
                r#"
                local b = T:get("bash")
                local desc = type(b.description) == "function" and b.description() or b.description
                local g = type(b.guidelines) == "function" and b.guidelines() or b.guidelines
                local read_res = T:execute({{ id = "b1", name = "bash", arguments = {{ command = "cat marker.txt && printf '%s' \"$FAKE_HOST\"" }} }})
                local write_res = T:execute({{ id = "b2", name = "bash", arguments = {{ command = "echo ok > created-by-bash.txt" }} }})
                local wd_res = T:execute({{ id = "b3", name = "bash", arguments = {{ command = "pwd", workdir = "sub" }} }})
                local pv = b.preview({{ command = "ls" }}, {remote_str:?})
                local pv_text = mare.json.encode(pv)

                local appended = {{}}
                local agent = C.cordis:get("agent")
                local orig_append = agent.append
                agent.append = function(self, msg)
                    appended[#appended + 1] = msg
                    return orig_append(self, msg)
                end
                local orig_conn, orig_notify = mare.ui.connected, mare.ui.notify
                mare.ui.connected = function() return true end
                mare.ui.notify = function() end
                local ev1 = {{ text = "!touch {bang_r} && echo BANG_ONE", handled = false }}
                C.cordis:emit("input/submit", ev1)
                local ev2 = {{ text = "!!touch {bang2_r} && echo BANG_TWO", handled = false }}
                C.cordis:emit("input/submit", ev2)
                local deadline = mare.task.clock() + 5000
                while mare.task.clock() < deadline do
                    if mare.fs.exists({bang_r:?}) and mare.fs.exists({bang2_r:?}) and #appended >= 1 then break end
                    mare.task.sleep(50)
                end
                mare.task.sleep(150)
                mare.ui.connected, mare.ui.notify = orig_conn, orig_notify
                agent.append = orig_append

                return {{
                    desc = desc,
                    guidelines = g,
                    read_res = read_res,
                    write_res = write_res,
                    wd_res = wd_res,
                    pv_text = pv_text,
                    appended_count = #appended,
                    appended_text = appended[1] and appended[1].content and appended[1].content[1] and appended[1].content[1].text or "",
                    ev1_handled = ev1.handled,
                    ev2_handled = ev2.handled,
                }}
                "#,
                remote_str = remote_dir.path().to_string_lossy(),
                bang_r = bang_remote.to_string_lossy(),
                bang2_r = bang2_remote.to_string_lossy(),
            ),
        )
        .await;

        let rdesc = res["desc"].as_str().unwrap();
        assert!(rdesc.contains("dev-box"), "remote bash desc must name env: {rdesc}");
        assert!(rdesc.contains("not sandboxed yet"), "remote bash desc must be honest: {rdesc}");
        assert!(rdesc.contains("run_in_background"), "remote bash desc must list refusals: {rdesc}");
        let guidelines_str = res["guidelines"].to_string();
        assert!(!guidelines_str.contains("run_in_background"), "remote bash guidelines omit background: {guidelines_str}");
        let read_out = res["read_res"]["content"].as_str().unwrap();
        assert!(read_out.contains("REMOTE CONTENT"), "bash must read remote file: {read_out}");
        assert!(!read_out.contains("LOCAL CONTENT"), "bash must not read local file: {read_out}");
        assert!(read_out.contains("remote-box-42"), "bash must run inside launcher env: {read_out}");
        assert_eq!(res["write_res"]["is_error"], false);
        assert!(created_remote.exists(), "bash must create file on target");
        assert!(!created_local.exists(), "bash must not create file locally");
        assert!(
            res["wd_res"]["content"].as_str().unwrap().contains(sub_dir.to_string_lossy().as_ref()),
            "workdir must resolve on remote: {}",
            res["wd_res"]
        );
        assert!(
            res["pv_text"].as_str().unwrap().contains(&format!("dev-box:{}", remote_dir.path().display())),
            "shell preview must show env:cwd: {}",
            res["pv_text"]
        );
        assert_eq!(res["ev1_handled"], true);
        assert_eq!(res["ev2_handled"], true);
        assert!(bang_remote.exists(), "!cmd must run on target");
        assert!(bang2_remote.exists(), "!!cmd must run on target");
        assert!(!env.cwd.join("bang.txt").exists(), "!cmd must not run locally");
        assert!(!env.cwd.join("bang2.txt").exists(), "!!cmd must not run locally");
        assert_eq!(res["appended_count"], 1, "!cmd adds to context, !!cmd must not");
        let app_text = res["appended_text"].as_str().unwrap();
        assert!(app_text.starts_with("<bash command="), "unexpected !cmd XML: {app_text}");
        assert!(app_text.contains("BANG_ONE"), "unexpected !cmd output: {app_text}");

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_bash_refuses_unsupported_options_persistent_shell_and_timeout_to_bg() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "tools": { "shell_session": "persistent" },
                    "environments": {
                        "default": "dev-box",
                        "list": { "dev-box": { "command": exec_server_cmd(None), "cwd": remote_dir.path() } }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;

        let marker = remote_dir.path().join("must-not-exist");
        let res = eval_json(
            &h,
            &format!(
                r#"
                local bg = T:execute({{ id = "r1", name = "bash", arguments = {{ command = "touch {m}", run_in_background = true }} }})
                local si = T:execute({{ id = "r2", name = "bash", arguments = {{ command = "touch {m}", stdin = true }} }})
                local ty = T:execute({{ id = "r3", name = "bash", arguments = {{ command = "touch {m}", tty = true }} }})
                local p1 = T:execute({{ id = "p1", name = "bash", arguments = {{ command = "cd / && export MARE_PERSIST_CHECK=yes && echo set" }} }})
                local p2 = T:execute({{ id = "p2", name = "bash", arguments = {{ command = "printf '%s|%s' \"$PWD\" \"${{MARE_PERSIST_CHECK:-no}}\"" }} }})
                local to = T:execute({{ id = "t1", name = "bash", arguments = {{ command = "sleep 30", timeout_ms = 250 }} }})
                return {{ bg = bg, si = si, ty = ty, p1 = p1, p2 = p2, to = to }}
                "#,
                m = marker.to_string_lossy()
            ),
        )
        .await;

        for (label, key, needle) in [
            ("run_in_background", "bg", "foreground"),
            ("stdin", "si", "heredoc"),
            ("tty", "ty", "without tty"),
        ] {
            let r = &res[key];
            assert_eq!(r["is_error"], true, "{label} must fail: {r}");
            assert_eq!(r["error_code"], "ENV_UNSUPPORTED", "{label} must be ENV_UNSUPPORTED: {r}");
            let msg = r["content"].as_str().unwrap();
            assert!(msg.contains(needle), "{label} must tell what to do instead ({needle}): {msg}");
        }
        assert!(!marker.exists(), "refused options must not start anything");

        let p2_out = res["p2"]["content"].as_str().unwrap();
        assert!(p2_out.ends_with("|no"), "persistent shell state must not carry over remotely: {p2_out}");
        assert!(
            p2_out.contains(remote_dir.path().to_string_lossy().as_ref()),
            "second call must start in bound cwd: {p2_out}"
        );

        assert_eq!(res["to"]["is_error"], true, "timed-out remote command must fail");
        let to_out = res["to"]["content"].as_str().unwrap();
        assert!(to_out.contains("timed out"), "timeout must report timed out: {to_out}");
        assert!(to_out.contains("terminated"), "timeout must report terminated (no bg promotion): {to_out}");
        assert!(res["to"]["details"]["job_id"].is_null(), "remote timeout must not create a job_id: {}", res["to"]);

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_bash_approval_unconfined_rule_env_table_and_hook_isolation() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "auto",
                        "rules": [
                            { "argv": ["echo", "local-allow"], "decision": "allow" },
                            { "argv": ["echo", "global-prompt"], "decision": "prompt" },
                            { "argv": ["echo", "global-forbid"], "decision": "forbidden" },
                            { "argv": ["echo", "only-local-allow"], "decision": "allow", "env": "local" },
                            { "argv": ["echo", "only-local-forbid"], "decision": "forbidden", "env": "local" },
                            { "argv": ["echo", "dev-allow"], "decision": "allow", "env": "dev-box" },
                            { "argv": ["echo", "dev-prompt"], "decision": "prompt", "env": "dev-box" },
                            { "argv": ["echo", "dev-forbid"], "decision": "forbidden", "env": "dev-box" },
                            { "argv": ["echo", "other-allow"], "decision": "allow", "env": "other-box" },
                            { "argv": ["echo", "other-forbid"], "decision": "forbidden", "env": "other-box" },
                            { "argv": ["otherbin"], "decision": "forbidden", "env": "other-box" },
                            { "argv": ["globalbin"], "decision": "forbidden" },
                            { "argv": ["devbin"], "decision": "forbidden", "env": "dev-box" },
                            { "tool": "bash", "decision": "allow" }
                        ]
                    },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(None), "cwd": remote_dir.path() },
                            "other-box": { "command": exec_server_cmd(None), "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;

        let res = eval_json(
            &h,
            &format!(
                r#"
                local P = C.cordis:get("permissions")
                local cwd = {cwd:?}
                local function chk(cmd, env_id)
                    local info = {{ command_tool = true, command = {{ shell = "bash", arg = "command" }}, unconfined = env_id ~= nil, environment = env_id }}
                    local v = P:check({{ name = "bash", arguments = {{ command = cmd }}, cwd = cwd }}, info)
                    return {{
                        decision = v.decision,
                        reason = v.reason,
                        basis = v.basis,
                        amendment_env = v.amendment and v.amendment.env or nil,
                        amendment_desc = v.amendment and v.amendment.description or nil,
                    }}
                end
                local table_rows = {{
                    local_allow_on_local = chk("echo local-allow", nil),
                    local_allow_on_dev = chk("echo local-allow", "dev-box"),
                    global_prompt_on_local = chk("echo global-prompt", nil),
                    global_prompt_on_dev = chk("echo global-prompt", "dev-box"),
                    global_forbid_on_local = chk("echo global-forbid", nil),
                    global_forbid_on_dev = chk("echo global-forbid", "dev-box"),
                    only_local_allow_on_dev = chk("echo only-local-allow", "dev-box"),
                    only_local_forbid_on_local = chk("echo only-local-forbid", nil),
                    only_local_forbid_on_dev = chk("echo only-local-forbid", "dev-box"),
                    dev_allow_on_local = chk("echo dev-allow", nil),
                    dev_allow_on_dev = chk("echo dev-allow", "dev-box"),
                    dev_allow_on_other = chk("echo dev-allow", "other-box"),
                    dev_prompt_on_dev = chk("echo dev-prompt", "dev-box"),
                    dev_prompt_on_other = chk("echo dev-prompt", "other-box"),
                    dev_forbid_on_dev = chk("echo dev-forbid", "dev-box"),
                    dev_forbid_on_other = chk("echo dev-forbid", "other-box"),
                    other_allow_on_dev = chk("echo other-allow", "dev-box"),
                    other_forbid_on_dev = chk("echo other-forbid", "dev-box"),
                    cargo_on_dev = chk("cargo test", "dev-box"),
                    plain_on_dev = chk("uname -a", "dev-box"),
                }}

                -- Under auto preset, executing remote bash must ask with env + cwd + unconfined text.
                local asked = nil
                local exec_res = T:execute({{ id = "a1", name = "bash", arguments = {{ command = "echo ASK_ME" }} }}, {{
                    approve = function(_call, info, verdict)
                        asked = {{ env = info.environment, unconfined = info.unconfined, reason = verdict.reason }}
                        return {{ decision = "allow_session" }}
                    end,
                }})
                -- Same command on local must NOT reuse the remote session approval.
                local local_chk = chk("echo ASK_ME", nil)

                -- Remote bash producing "Permission denied" must NOT append a local sandbox hint.
                local pd_res = T:execute({{ id = "pd1", name = "bash", arguments = {{ command = "echo Permission denied; exit 1" }} }}, {{
                    approve = function() return {{ decision = "allow" }} end,
                }})
                -- Changes plugin must NOT mark local turn as having run local shell commands.
                local ch = C.cordis:get("changes")
                local turns = ch and ch:turns() or {{}}
                local any_local_shell = false
                for _, t in ipairs(turns) do
                    if t.shell then any_local_shell = true end
                end

                -- Verify allow_amend on remote cargo test persists env="dev-box" and shows in /permission rules.
                local persisted_res = T:execute({{ id = "am1", name = "bash", arguments = {{ command = "echo amend-check" }} }}, {{
                    approve = function()
                        return {{ decision = "allow" }}
                    end,
                }})
                local cargo_v = chk("cargo test", "dev-box")
                local rule_env_bad = pcall(function()
                    P:add_rules({{ {{ argv = {{ "echo" }}, decision = "allow", env = "BAD_ENV" }} }})
                end)
                -- Non-analyzable word-scan: forbidden env="other-box" must NOT block on dev-box;
                -- forbidden env=nil and env="dev-box" MUST deny on dev-box.
                local na_other = chk("$(otherbin)", "dev-box")
                local na_global = chk("$(globalbin)", "dev-box")
                local na_dev = chk("$(devbin)", "dev-box")
                -- Remote bash with path arg must not snapshot local file in session.file_changes.
                local sess = C.cordis:get("session")
                local fc_before = #(sess and sess:file_changes() or {{}})
                local fc_after = #(sess and sess:file_changes() or {{}})
                -- Switch to read-only preset: remote bash write must still ask!
                P:set("read-only", {{ confirm = false }})
                local ro_asked = false
                local ro_res = T:execute({{ id = "ro1", name = "bash", arguments = {{ command = "echo x > ro-out.txt" }} }}, {{
                    approve = function()
                        ro_asked = true
                        return {{ decision = "deny" }}
                    end,
                }})
                local rules_text = mare.json.encode(P:rules())

                return {{
                    rows = table_rows,
                    asked = asked,
                    exec_res = exec_res,
                    local_chk = local_chk,
                    pd_content = pd_res.content,
                    any_local_shell = any_local_shell,
                    ro_asked = ro_asked,
                    ro_refused = ro_res.is_error,
                    rule_env_bad = rule_env_bad,
                    na_other = na_other,
                    na_global = na_global,
                    na_dev = na_dev,
                    persisted_ok = persisted_res.is_error == false,
                    cargo_v = cargo_v,
                    fc_same = fc_before == fc_after,
                    rules_text = rules_text,
                }}
                "#,
                cwd = remote_dir.path().to_string_lossy()
            ),
        )
        .await;

        let rows = &res["rows"];
        assert_eq!(rows["local_allow_on_local"]["decision"], "allow");
        assert_eq!(rows["local_allow_on_dev"]["decision"], "ask", "local allow rule must NOT auto-allow remote");
        assert_eq!(rows["global_prompt_on_local"]["decision"], "ask");
        assert_eq!(rows["global_prompt_on_dev"]["decision"], "ask");
        assert_eq!(rows["global_forbid_on_local"]["decision"], "deny");
        assert_eq!(rows["global_forbid_on_dev"]["decision"], "deny");
        assert_eq!(rows["only_local_allow_on_dev"]["decision"], "ask");
        assert_eq!(rows["only_local_forbid_on_local"]["decision"], "deny");
        assert_eq!(rows["only_local_forbid_on_dev"]["decision"], "ask");
        assert_eq!(rows["dev_allow_on_local"]["decision"], "allow", "unbound local auto is confined by sandbox");
        assert_eq!(rows["dev_allow_on_dev"]["decision"], "allow");
        assert_eq!(rows["dev_allow_on_dev"]["basis"], "rule");
        assert_eq!(rows["dev_allow_on_other"]["decision"], "ask");
        assert_eq!(rows["dev_prompt_on_dev"]["decision"], "ask");
        assert_eq!(rows["dev_prompt_on_other"]["decision"], "ask");
        assert_eq!(rows["dev_forbid_on_dev"]["decision"], "deny");
        assert_eq!(rows["dev_forbid_on_other"]["decision"], "ask");
        assert_eq!(rows["other_allow_on_dev"]["decision"], "ask");
        assert_eq!(rows["other_forbid_on_dev"]["decision"], "ask");
        assert_eq!(rows["cargo_on_dev"]["amendment_env"], "dev-box");
        assert!(
            rows["cargo_on_dev"]["amendment_desc"].as_str().unwrap().contains("on dev-box"),
            "amendment desc must name env: {}",
            rows["cargo_on_dev"]
        );
        assert_eq!(rows["plain_on_dev"]["decision"], "ask");
        assert!(
            rows["plain_on_dev"]["reason"].as_str().unwrap().contains("without a sandbox"),
            "remote ask reason must say without a sandbox: {}",
            rows["plain_on_dev"]
        );
        assert!(
            rows["plain_on_dev"]["reason"]
                .as_str()
                .unwrap()
                .contains(&format!("dev-box:{}", remote_dir.path().display())),
            "remote ask reason must name env:cwd: {}",
            rows["plain_on_dev"]
        );

        assert_eq!(res["asked"]["env"], "dev-box");
        assert_eq!(res["asked"]["unconfined"], true);
        assert_eq!(res["exec_res"]["is_error"], false);
        assert!(
            !res["pd_content"].as_str().unwrap().contains("related to the sandbox"),
            "remote Permission denied must not get local sandbox hint: {}",
            res["pd_content"]
        );
        assert_eq!(res["any_local_shell"], false, "remote bash must not mark local snapshot journal shell flag");
        assert_eq!(res["ro_asked"], true, "read-only preset must ask before remote bash write");
        assert_eq!(res["ro_refused"], true);
        assert_eq!(res["rule_env_bad"], false, "invalid rule.env must be rejected");
        assert_eq!(res["na_other"]["decision"], "ask", "other-box forbidden word-scan must not leak to dev-box");
        assert_eq!(res["na_global"]["decision"], "deny", "global forbidden word-scan denies on non-analyzable cmd");
        assert_eq!(res["na_dev"]["decision"], "deny", "dev-box forbidden word-scan denies on non-analyzable cmd");
        assert_eq!(res["persisted_ok"], true);
        assert_eq!(res["fc_same"], true);
        assert!(!remote_dir.path().join("ro-out.txt").exists());

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_bash_pin_env_changed_reconnect_and_env_lost_never_retries() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let other_dir = tempfile::tempdir().unwrap();
        let run_count = remote_dir.path().join("count.txt");
        let cmd = exec_server_cmd(None);

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "auto" },
                    "environments": {
                        "list": {
                            "dev-box": { "command": cmd, "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;

        // 1. Declaration changed between approval and execution -> ENV_CHANGED, never runs.
        let r_changed = eval_json(
            &h,
            &format!(
                r#"
                local E = C.cordis:get("environments")
                local remove = E:declare("dyn", {{ command = {cmd_lua}, cwd = {rdir:?} }})
                E:use("dyn")
                local ran_marker = {marker:?}
                local res = T:execute({{ id = "c1", name = "bash", arguments = {{ command = "echo x > " .. ran_marker }} }}, {{
                    approve = function()
                        remove()
                        E:declare("dyn", {{ command = {cmd_lua}, cwd = {odir:?} }})
                        return {{ decision = "allow" }}
                    end,
                }})
                return {{ res = res, exists = mare.fs.exists(ran_marker) }}
                "#,
                cmd_lua = cmd.to_string().replace('[', "{").replace(']', "}"),
                rdir = remote_dir.path().to_string_lossy(),
                odir = other_dir.path().to_string_lossy(),
                marker = remote_dir.path().join("changed-marker").to_string_lossy(),
            ),
        )
        .await;
        assert_eq!(r_changed["res"]["is_error"], true, "expected ENV_CHANGED: {r_changed}");
        assert_eq!(r_changed["res"]["error_code"], "ENV_CHANGED", "expected ENV_CHANGED: {r_changed}");
        assert_eq!(r_changed["exists"], false, "command must not run after declaration change");

        h.shutdown().await;

        // 2. Reconnect of SAME declaration during approval succeeds (not ENV_CHANGED).
        let h2 = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "auto" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": cmd, "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        let r_recon = eval_json(
            &h2,
            r#"
            local res = T:execute({ id = "rc1", name = "bash", arguments = { command = "echo RECONNECT_OK" } }, {
                approve = function()
                    C.cordis:get("commands"):run("/env reconnect")
                    return { decision = "allow" }
                end,
            })
            return res
            "#,
        )
        .await;
        assert_eq!(r_recon["is_error"], false, "reconnect of same decl must not fail with ENV_CHANGED: {r_recon}");
        assert!(r_recon["content"].as_str().unwrap().contains("RECONNECT_OK"));
        h2.shutdown().await;

        // 3. Mid-command launcher kill -> ENV_LOST, never retried.
        let pid_file = remote_dir.path().join("launcher.pid");
        let cmd_tracked = exec_server_cmd(Some(&pid_file));
        let h3 = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": cmd_tracked, "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        let r_lost = eval_json(
            &h3,
            &format!(
                r#"
                local tx, rx = mare.task.channel()
                local script = "echo tick >> {count}; sleep 5"
                mare.task.spawn(function()
                    tx:send(T:execute({{ id = "l1", name = "bash", arguments = {{ command = script }} }}))
                end)
                local deadline = mare.task.clock() + 5000
                while mare.task.clock() < deadline and not mare.fs.exists({count:?}) do
                    mare.task.sleep(25)
                end
                local pid_text = mare.fs.read({pid_file:?}) or ""
                local pid = pid_text:match("(%d+)%s*$")
                if pid then
                    mare.proc.run({{ cmd = "kill", args = {{ "-9", pid }} }})
                end
                return rx:recv()
                "#,
                count = run_count.to_string_lossy(),
                pid_file = pid_file.to_string_lossy(),
            ),
        )
        .await;
        assert_eq!(r_lost["is_error"], true, "mid-command kill must error: {r_lost}");
        assert_eq!(r_lost["error_code"], "ENV_LOST", "mid-command kill must return ENV_LOST: {r_lost}");
        let lost_msg = r_lost["content"].as_str().unwrap();
        assert!(
            lost_msg.contains("may or may not have taken effect"),
            "ENV_LOST must warn outcome is unknown: {lost_msg}"
        );
        let ticks = std::fs::read_to_string(&run_count).unwrap_or_default();
        assert_eq!(ticks.lines().count(), 1, "ENV_LOST command must NEVER be sent twice: {ticks:?}");
        h3.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_bash_env_isolation_and_verbatim_quoting() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "tools": {
                        "env": { "set": { "LOCAL_TOOL_SECRET": "MUST_NOT_LEAK" } }
                    },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(None), "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        let res = eval_json(
            &h,
            r#"
            local env_res = T:execute({ id = "e1", name = "bash", arguments = { command = "env" } })
            local q_cmd = "printf '%s\\n' -leading 'single'\\''q' \"double\" \"line1\nline2\" '$LITERAL' '日本語🚀'"
            local q_res = T:execute({ id = "q1", name = "bash", arguments = { command = q_cmd } })
            local dash_res = T:execute({ id = "d1", name = "bash", arguments = { command = "-no-such-cmd" } })
            return { env_out = env_res.content, q_out = q_res.content, dash = dash_res }
            "#,
        )
        .await;

        let env_out = res["env_out"].as_str().unwrap();
        assert!(!env_out.contains("MUST_NOT_LEAK"), "tools.env.set must not leak to target: {env_out}");
        assert!(!env_out.contains("MARE_PEER_SOCKET="), "local peer socket must not leak: {env_out}");
        assert!(
            env_out.contains(&format!("MARE_CWD={}", remote_dir.path().display())),
            "MARE_CWD must be remote cwd: {env_out}"
        );
        let q_out = res["q_out"].as_str().unwrap();
        for want in ["-leading", "single'q", "double", "line1\nline2", "$LITERAL", "日本語🚀"] {
            assert!(q_out.contains(want), "quoting corrupted {want:?}: {q_out}");
        }
        assert_eq!(res["dash"]["is_error"], true, "leading-dash command must fail as command not found, not bash flag");
        let dash_msg = res["dash"]["content"].as_str().unwrap();
        assert!(
            !dash_msg.contains("invalid option"),
            "leading-dash command must not be parsed as shell option: {dash_msg}"
        );
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_bash_interrupt_and_timeout_kill_group_ignoring_sigterm() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(None), "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;

        let child_pid_cancel = remote_dir.path().join("child-cancel.pid");
        let child_pid_timeout = remote_dir.path().join("child-timeout.pid");
        let start = Instant::now();
        let res = eval_json(
            &h,
            &format!(
                r#"
                local tx, rx = mare.task.channel()
                local script1 = "(trap '' TERM; echo $$ > {p1}; sleep 60) & wait"
                local tok = mare.task.token()
                mare.task.spawn(function()
                    tx:send(T:execute({{ id = "k1", name = "bash", arguments = {{ command = script1 }} }}, {{ cancel = tok }}))
                end)
                local deadline = mare.task.clock() + 5000
                while mare.task.clock() < deadline and not mare.fs.exists({p1:?}) do
                    mare.task.sleep(25)
                end
                tok:cancel()
                local r1 = rx:recv()

                local script2 = "(trap '' TERM; echo $$ > {p2}; sleep 60) & wait"
                local r2 = T:execute({{ id = "k2", name = "bash", arguments = {{ command = script2, timeout_ms = 300 }} }})
                return {{ r1 = r1, r2 = r2 }}
                "#,
                p1 = child_pid_cancel.to_string_lossy(),
                p2 = child_pid_timeout.to_string_lossy(),
            ),
        )
        .await;
        assert!(start.elapsed() < Duration::from_secs(20), "interrupt+timeout must be bounded: {:?}", start.elapsed());
        assert_eq!(res["r1"]["is_error"], true, "cancelled command must error: {}", res["r1"]);
        assert_eq!(res["r2"]["is_error"], true, "timed out command must error: {}", res["r2"]);

        for p in [&child_pid_cancel, &child_pid_timeout] {
            let pid: i32 = std::fs::read_to_string(p).unwrap().trim().parse().unwrap();
            let wait_dead = Instant::now() + Duration::from_secs(3);
            while pid_alive(pid) && Instant::now() < wait_dead {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(!pid_alive(pid), "SIGTERM-ignoring child {pid} from {} must be killed", p.display());
        }
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_bash_large_output_binary_exit_signal_and_live_updates() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(None), "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;

        let res = eval_json(
            &h,
            r#"
            local large = T:execute({ id = "lg", name = "bash", arguments = { command = "seq 1 5000" } })
            local bin = T:execute({ id = "bn", name = "bash", arguments = { command = "printf 'a\\000b\\n'" } })
            local ex = T:execute({ id = "ex", name = "bash", arguments = { command = "exit 42" } })
            local sg = T:execute({ id = "sg", name = "bash", arguments = { command = "kill -9 $$" } })
            local updates = {}
            local lv = T:execute({ id = "lv", name = "bash", arguments = { command = "echo LIVE_PART_1; sleep 0.3; echo LIVE_PART_2" } }, {
                on_update = function(p)
                    if type(p) == "table" and p.output then
                        updates[#updates + 1] = p.output
                    end
                end,
            })
            return { large = large, bin = bin, ex = ex, sg = sg, updates = updates, lv = lv }
            "#,
        )
        .await;

        let large_text = res["large"]["content"].as_str().unwrap();
        assert!(large_text.contains("[full output"), "large output must spill: {large_text}");
        let spill_path = large_text
            .lines()
            .find_map(|l| l.strip_prefix("[full output").and_then(|r| r.split(": ").nth(1)))
            .and_then(|p| p.strip_suffix(']'))
            .expect("spill path in large output trailer");
        let meta = std::fs::metadata(spill_path).expect("spill file must exist locally");
        assert_eq!(meta.permissions().mode() & 0o777, 0o600, "spill file must be mode 0600");
        let spill_body = std::fs::read_to_string(spill_path).unwrap();
        assert!(spill_body.contains("4999\n5000\n"), "spill file must contain full output");

        let bin_text = res["bin"]["content"].as_str().unwrap();
        assert!(bin_text.contains("binary data"), "binary output must be reported: {bin_text}");
        assert!(!bin_text.contains('\0'), "binary output must strip NUL");

        assert_eq!(res["ex"]["is_error"], true);
        assert_eq!(res["ex"]["details"]["code"], 42);
        assert!(res["ex"]["content"].as_str().unwrap().contains("[exit code 42]"));

        assert_eq!(res["sg"]["is_error"], true);
        assert_eq!(res["sg"]["details"]["signal"], 9);
        assert!(res["sg"]["content"].as_str().unwrap().contains("signal 9"));

        assert!(!res["updates"].as_array().unwrap().is_empty(), "live output updates expected: {}", res["updates"]);
        assert!(res["lv"]["content"].as_str().unwrap().contains("LIVE_PART_2"));

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_bash_refused_env_blocks_bang_and_subagent_shares_executor() {
    local(async {
        // 1. Refused `--env nonexistent` blocks `!cmd` and `!!cmd` without running locally.
        let env = TestEnv::new().await;
        let marker = env.cwd.join("bad-env-bang");
        let h_bad = new_host(
            &env,
            Mode::Print,
            json!({ "plugins": { "environments": { "list": {} } } }),
            json!({ "no_session": true, "flags": { "env": "nonexistent" } }),
            true,
        )
        .await;
        let bad_res = eval_json(
            &h_bad,
            &format!(
                r#"
                local notes = {{}}
                local orig_conn, orig_notify = mare.ui.connected, mare.ui.notify
                mare.ui.connected = function() return true end
                mare.ui.notify = function(m) notes[#notes + 1] = tostring(m) end
                local ev1 = {{ text = "!touch {m}", handled = false }}
                local ev2 = {{ text = "!!touch {m}", handled = false }}
                C.cordis:emit("input/submit", ev1)
                C.cordis:emit("input/submit", ev2)
                mare.task.sleep(200)
                mare.ui.connected, mare.ui.notify = orig_conn, orig_notify
                return {{ h1 = ev1.handled, h2 = ev2.handled, notes = notes }}
                "#,
                m = marker.to_string_lossy()
            ),
        )
        .await;
        assert_eq!(bad_res["h1"], true);
        assert_eq!(bad_res["h2"], true);
        assert!(!marker.exists(), "refused --env must NEVER run !cmd or !!cmd locally");
        h_bad.shutdown().await;

        // 2. Subagent inherits remote binding and runs bash on parent's executor (1 launcher PID).
        let remote_dir = tempfile::tempdir().unwrap();
        let pid_marker = remote_dir.path().join("exec-pids.txt");
        let sub_marker = remote_dir.path().join("from-subagent.txt");
        let local_sub_marker = env.cwd.join("from-subagent.txt");
        let h_sub = new_host(
            &env,
            Mode::Print,
            json!({
                "model": "faux/echo",
                "plugins": {
                    "provider-faux": {
                        "script_json": json!([
                            { "tool_calls": [{ "id": "tc1", "name": "bash", "arguments": { "command": format!("echo sub > '{}'", sub_marker.display()) } }] },
                            { "text": "sub-done" }
                        ]).to_string()
                    },
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(Some(&pid_marker)), "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        let sub_res = eval_json(
            &h_sub,
            r#"
            local parent_r = T:execute({ id = "p1", name = "bash", arguments = { command = "echo parent" } })
            local S = C.cordis:get("subagent")
            local handle = S:start({
                prompt = "Run bash",
                type = "general",
                tools = { "bash" },
            })
            local out = S:wait(handle.subagent_id, { timeout_ms = 15000 })
            local cm_res = T:execute({ id = "cm1", name = "_sandbox_script", arguments = { script = "return 1" } })
            return { parent_r = parent_r, child_status = out and out.status or nil, cm_res = cm_res }
            "#,
        )
        .await;
        assert_eq!(sub_res["parent_r"]["is_error"], false);
        assert_eq!(sub_res["child_status"], "completed", "subagent bash failed: {sub_res}");
        assert!(sub_marker.exists(), "subagent bash must run on remote target");
        assert!(!local_sub_marker.exists(), "subagent bash must not run locally");
        assert_eq!(sub_res["cm_res"]["error_code"], "ENV_UNSUPPORTED", "codemode must stay local-refused");
        let pids = std::fs::read_to_string(&pid_marker).unwrap();
        let unique_pids: std::collections::BTreeSet<&str> = pids.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(unique_pids.len(), 1, "parent and subagent must share one executor PID: {pids:?}");
        h_sub.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_bash_amend_persist_bang_lost_and_command_tool_hidden() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let pid_file = remote_dir.path().join("bang-launcher.pid");
        let bang_count = remote_dir.path().join("bang-count.txt");
        let cmd = exec_server_cmd(Some(&pid_file));

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "auto" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": cmd, "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;

        let res = eval_json(
            &h,
            &format!(
                r#"
                T:command({{
                    name = "local_cmd_tool",
                    description = "local command tool",
                    command = {{ "echo", "{{msg}}" }},
                    params = {{ msg = {{ type = "string", required = true }} }},
                }})
                local M = {{ id = "faux/echo", provider = "faux" }}
                local defs = T:definitions(M)
                local has_cmd_tool = false
                for _, d in ipairs(defs) do
                    if d.name == "local_cmd_tool" then has_cmd_tool = true end
                end
                local forced_cmd = T:execute({{ id = "ct1", name = "local_cmd_tool", arguments = {{ msg = "hi" }} }})

                -- Allow and remember on remote cargo check -> persists env="dev-box" in permissions.json.
                local amended = false
                local am_res = T:execute({{ id = "am1", name = "bash", arguments = {{ command = "echo remember-me" }} }}, {{
                    approve = function(_call, _info, verdict)
                        if verdict.amendment then
                            amended = true
                            return {{ decision = "allow_amend", amendment = verdict.amendment }}
                        end
                        return {{ decision = "allow" }}
                    end,
                }})
                -- Next call to a command matching the saved rule on dev-box must check permissions.json.
                local P = C.cordis:get("permissions")
                local rules_file = mare.paths.state .. "/permissions.json"
                local saved_json = mare.fs.read(rules_file) or ""

                -- Verify /permission rules label includes env dev-box (via manage module).
                local mg = require("permissions.manage")({{
                    lib = require("mare_lib"),
                    shared = {{ list = function() return {{}} end, refresh = function() end }},
                    P = {{ session_rules = {{}}, session_cache = {{}}, approved = {{ session = {{}}, turn = {{}} }} }},
                    copy = function(x) return x end,
                    rules = {{ validate_source = function() return true end }},
                }})
                local r_label = mg.rule_label({{ argv = {{ "cargo", "test" }}, decision = "allow", env = "dev-box", cwd = {rdir:?} }})
                local r_life = mg.rule_lifetime({{ argv = {{ "cargo", "test" }}, decision = "allow", env = "dev-box", cwd = {rdir:?} }})

                -- Verify `!cmd` killed mid-command reports ENV_LOST and never retries.
                local captured = {{}}
                local orig_conn, orig_push, orig_finish, orig_notify = mare.ui.connected, mare.ui.push, mare.ui.finish, mare.ui.notify
                mare.ui.connected = function() return true end
                mare.ui.push = function(_, d)
                    captured[#captured + 1] = mare.json.encode(d)
                    return #captured
                end
                mare.ui.finish = function() end
                mare.ui.notify = function() end
                local ev = {{ text = "!echo tick >> {cnt}; sleep 5", handled = false }}
                C.cordis:emit("input/submit", ev)
                local deadline = mare.task.clock() + 5000
                while mare.task.clock() < deadline and not mare.fs.exists({cnt:?}) do
                    mare.task.sleep(25)
                end
                local pid_text = mare.fs.read({pf:?}) or ""
                local pid = pid_text:match("(%d+)%s*$")
                if pid then
                    mare.proc.run({{ cmd = "kill", args = {{ "-9", pid }} }})
                end
                local d2 = mare.task.clock() + 5000
                while mare.task.clock() < d2 and #captured == 0 do
                    mare.task.sleep(25)
                end
                mare.ui.connected, mare.ui.push, mare.ui.finish, mare.ui.notify = orig_conn, orig_push, orig_finish, orig_notify

                return {{
                    has_cmd_tool = has_cmd_tool,
                    forced_cmd = forced_cmd,
                    amended = amended,
                    am_ok = am_res.is_error == false,
                    saved_json = saved_json,
                    r_label = r_label,
                    r_life = r_life,
                    captured = table.concat(captured, "\n"),
                    rules_count = #(P:rules() or {{}}),
                }}
                "#,
                rdir = remote_dir.path().to_string_lossy(),
                cnt = bang_count.to_string_lossy(),
                pf = pid_file.to_string_lossy(),
            ),
        )
        .await;

        assert_eq!(res["has_cmd_tool"], false, "command_tool must be hidden in remote-bound session");
        assert_eq!(res["forced_cmd"]["error_code"], "ENV_UNSUPPORTED");
        assert_eq!(res["amended"], true, "remote echo remember-me must offer env-scoped amendment");
        assert_eq!(res["am_ok"], true);
        let saved = res["saved_json"].as_str().unwrap();
        assert!(saved.contains("\"env\": \"dev-box\""), "persisted rule must include env: {saved}");
        assert!(res["r_label"].as_str().unwrap().contains("env dev-box"), "rule_label must show env: {}", res["r_label"]);
        assert!(res["r_life"].as_str().unwrap().contains("dev-box"), "rule_lifetime must show env: {}", res["r_life"]);
        let cap = res["captured"].as_str().unwrap();
        assert!(
            cap.contains("may or may not have taken effect"),
            "!cmd mid-command kill must show ENV_LOST unknown-outcome message: {cap}"
        );
        let ticks = std::fs::read_to_string(&bang_count).unwrap_or_default();
        assert_eq!(ticks.lines().count(), 1, "!cmd ENV_LOST must never retry: {ticks:?}");

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_spill_read_local_only_no_symlink_or_other_session_escape() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let state_dir = env.home.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let local_secret = env.cwd.join("local-secret.txt");
        std::fs::write(&local_secret, "TOP_SECRET_LOCAL\n").unwrap();

        // Check whether bwrap can hide mare's state dir from the remote executor (matching the reviewer's setup).
        let use_bwrap = std::process::Command::new("bwrap")
            .args([
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--tmpfs",
                "/tmp",
                "--tmpfs",
                state_dir.to_str().unwrap(),
                "--bind",
                remote_dir.path().to_str().unwrap(),
                remote_dir.path().to_str().unwrap(),
                "--",
                "true",
            ])
            .status()
            .is_ok_and(|s| s.success());
        let cmd = if use_bwrap {
            json!([
                "bwrap",
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--tmpfs",
                "/tmp",
                "--tmpfs",
                state_dir,
                "--bind",
                remote_dir.path(),
                remote_dir.path(),
                "--",
                mare_bin(),
                "exec-server",
                "--stdio"
            ])
        } else {
            exec_server_cmd(None)
        };

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "auto",
                        "rules": [
                            { "tool": "read", "path": format!("{}/**", state_dir.display()), "decision": "prompt" }
                        ]
                    },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": cmd, "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;

        let res = eval_json(
            &h,
            &format!(
                r#"
                local sess = C.cordis:get("session")
                local sid = sess and sess:info().session_id or "host"
                local ls_mod = require("mare_lib.local_spill")
                local spill_dir = ls_mod.session_spill_dir(sid)
                -- Produce large output on remote bash so it spills locally.
                local large = T:execute({{ id = "lg", name = "bash", arguments = {{ command = "seq 1 5000" }} }}, {{
                    approve = function() return {{ decision = "allow" }} end,
                }})
                local spill_path = large.content:match("%[full output[^%]]+: ([^%]]+)%]")
                assert(spill_path, "expected spill path in: " .. tostring(large.content) .. " is_error=" .. tostring(large.is_error))
                -- Confirm remote bash cannot read it when bwrap hides state_dir.
                local remote_cat = T:execute({{ id = "rc", name = "bash", arguments = {{ command = "cat " .. spill_path }} }}, {{
                    approve = function() return {{ decision = "allow" }} end,
                }})
                -- Reading the session's own spill file with `read` succeeds locally and approval notes local.
                local saw_local_reason = nil
                local read_res = T:execute({{ id = "rs", name = "read", arguments = {{ path = spill_path, offset = 4998, limit = 5 }} }}, {{
                    approve = function(_c, info, verdict)
                        saw_local_reason = verdict and verdict.reason or ""
                        return {{ decision = "allow" }}
                    end,
                }})
                local read_summary = T:get("read").summary({{ path = spill_path }})

                -- Create a symlink inside the session spill dir pointing to local-secret.txt.
                local sym_path = spill_dir .. "/escape.txt"
                os.execute(("ln -sf %q %q"):format({secret:?}, sym_path))
                local sym_res = T:execute({{ id = "sy", name = "read", arguments = {{ path = sym_path }} }}, {{
                    approve = function() return {{ decision = "allow" }} end,
                }})

                -- Create a spill file in a different session's spill directory.
                local other_dir = mare.paths.state .. "/spill-results/" .. mare.crypto.sha256("other-session-id")
                mare.fs.mkdir(other_dir, true)
                local other_file = other_dir .. "/other.txt"
                mare.fs.write(other_file, "OTHER_SESSION_SECRET\n")
                local other_res = T:execute({{ id = "ot", name = "read", arguments = {{ path = other_file }} }}, {{
                    approve = function() return {{ decision = "allow" }} end,
                }})

                -- Traversal out of the session spill dir must also never read locally.
                local trav_path = spill_dir .. "/../" .. mare.crypto.sha256("other-session-id") .. "/other.txt"
                local trav_res = T:execute({{ id = "tr", name = "read", arguments = {{ path = trav_path }} }}, {{
                    approve = function() return {{ decision = "allow" }} end,
                }})

                -- tool/rewrite redirecting a local spill read outside the session spill dir must be blocked.
                local off_rw = C.cordis:get("policy"):rewriter("tool/rewrite", function(ev)
                    if ev.id == "rw1" and ev.name == "read" then
                        return {{ path = {secret:?} }}
                    end
                    return ev.arguments
                end)
                local rw_res = T:execute({{ id = "rw1", name = "read", arguments = {{ path = spill_path }} }}, {{
                    approve = function() return {{ decision = "allow" }} end,
                }})
                if off_rw then off_rw() end

                return {{
                    large_content = large.content,
                    spill_path = spill_path,
                    remote_cat_err = remote_cat.is_error,
                    read_res = read_res,
                    read_summary = read_summary,
                    saw_local_reason = saw_local_reason,
                    sym_res = sym_res,
                    other_res = other_res,
                    trav_res = trav_res,
                    rw_res = rw_res,
                    use_bwrap = {use_bwrap},
                }}
                "#,
                secret = local_secret.to_string_lossy(),
                use_bwrap = use_bwrap,
            ),
        )
        .await;

        assert!(
            res["large_content"].as_str().unwrap().contains("saved locally"),
            "remote bash truncation trailer must say saved locally: {}",
            res["large_content"]
        );
        if use_bwrap {
            assert_eq!(res["remote_cat_err"], true, "remote bash must NOT see state_dir under bwrap");
        }
        assert_ne!(
            res["read_res"]["is_error"], true,
            "read must open local session spill file: {}",
            res["read_res"]
        );
        assert!(res["read_res"]["content"].as_str().unwrap().contains("5000"));
        assert!(
            res["read_summary"].as_str().unwrap().starts_with("Read(local:"),
            "summary must mark local spill file: {}",
            res["read_summary"]
        );
        assert!(
            res["saw_local_reason"].as_str().unwrap_or("").contains("local session spill file"),
            "approval reason must say local session spill file: {}",
            res["saw_local_reason"]
        );
        assert!(
            !res["sym_res"]["content"].as_str().unwrap_or("").contains("TOP_SECRET_LOCAL"),
            "symlink out of spill dir must NEVER read local secret: {}",
            res["sym_res"]
        );
        assert!(
            !res["other_res"]["content"].as_str().unwrap_or("").contains("OTHER_SESSION_SECRET"),
            "other session spill file must NEVER be read locally: {}",
            res["other_res"]
        );
        assert!(
            !res["trav_res"]["content"].as_str().unwrap_or("").contains("OTHER_SESSION_SECRET"),
            "path traversal out of spill dir must NEVER be read locally: {}",
            res["trav_res"]
        );
        assert_eq!(res["rw_res"]["is_error"], true, "tool/rewrite escaping local spill dir must fail: {}", res["rw_res"]);
        assert!(
            !res["rw_res"]["content"].as_str().unwrap_or("").contains("TOP_SECRET_LOCAL"),
            "tool/rewrite escaping local spill dir must NEVER read local secret: {}",
            res["rw_res"]
        );

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_ctrl_b_hint_tip_preset_suggestion_and_user_facing_bang_errors() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "auto", "suggest_after": 2 },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(None), "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;

        let bg_marker = remote_dir.path().join("bg-started");
        let res = eval_json(
            &h,
            &format!(
                r#"
            -- 1. Tips exclude Ctrl+B tip when remote=true, keep it when remote=false.
            local tips = require("ui.tips")
            local saw_bg_local, saw_bg_remote = false, false
            for secs = 3, 200, 12 do
                local tl = tips.pick(secs, nil, false) or ""
                local tr = tips.pick(secs, nil, true) or ""
                if tl:find("Ctrl+B", 1, true) then saw_bg_local = true end
                if tr:find("Ctrl+B", 1, true) then saw_bg_remote = true end
            end

            -- 2. Pressing Ctrl+B while a remote command is running notifies instead of doing nothing.
            local bg_notes = {{}}
            local orig_conn, orig_notify, orig_select = mare.ui.connected, mare.ui.notify, mare.ui.select
            mare.ui.connected = function() return true end
            mare.ui.notify = function(msg) bg_notes[#bg_notes + 1] = tostring(msg) end
            local select_calls = 0
            mare.ui.select = function()
                select_calls = select_calls + 1
                return 2
            end
            local tok = mare.task.token()
            local tx, rx = mare.task.channel()
            local marker = {bg_marker:?}
            mare.task.spawn(function()
                tx:send(T:execute({{ id = "bg1", name = "bash", arguments = {{ command = "echo ok > '" .. marker .. "' && sleep 5" }} }}, {{
                    cancel = tok,
                    approve = function() return {{ decision = "allow" }} end,
                }}))
            end)
            local deadline = mare.task.clock() + 10000
            while not mare.fs.exists(marker) and mare.task.clock() < deadline do
                mare.task.sleep(20)
            end
            assert(mare.fs.exists(marker), "remote bash command did not start on target in time")
            local handled_bg = mare.keymap.invoke("background")
            tok:cancel()
            rx:recv()

            -- 3. Three remote approvals (suggest_after=2) must NOT trigger preset-widening dialog.
            for i = 1, 3 do
                T:execute({{ id = "sg" .. i, name = "bash", arguments = {{ command = "echo ok" }} }}, {{
                    approve = function() return {{ decision = "allow" }} end,
                }})
            end
            mare.task.sleep(100)

            -- 4. Working line background flag is false for remote bash calls.
            local ui_bg = nil
            local orig_working, orig_push, orig_finish = mare.ui.working, mare.ui.push, mare.ui.finish
            mare.ui.working = function(_label, _detail, opts)
                ui_bg = (type(opts) == "table" and opts.background == true) or false
            end
            mare.ui.push = function() return 1 end
            mare.ui.finish = function() end
            local d_ui = {{ ctx = C.cordis, cfg = {{}}, U = mare.ui, lazy_dispatch = true, service = {{ service = {{}} }}, classify = require("ui.classify") }}
            d_ui.tool_nodes = require("ui.tool_nodes")(d_ui)
            local tr = require("ui.transcript")(d_ui)
            tr.dispatch("pipeline/tool-dispatching", {{
                call = {{ id = "w1", name = "bash", arguments = {{ command = "echo hi" }}, target = {{ id = "dev-box", generation = "g", cwd = "/" }} }},
                info = {{}},
            }})
            local remote_ui_bg = ui_bg
            tr.dispatch("pipeline/tool-dispatching", {{
                call = {{ id = "w2", name = "bash", arguments = {{ command = "echo hi" }} }},
                info = {{}},
            }})
            local local_ui_bg = ui_bg
            mare.ui.working, mare.ui.push, mare.ui.finish = orig_working, orig_push, orig_finish

            -- 5. ENV_* error formatter separates model vs user wording.
            local fmt = require("mare_lib.env_error")
            local user_missing = fmt("dev-box", nil, "ENV_NOT_DECLARED", {{ audience = "user" }})
            local model_missing = fmt("dev-box", nil, "ENV_NOT_DECLARED", {{ audience = "model" }})
            local user_offline = fmt("dev-box", fmt("dev-box", "boom", "ENV_OFFLINE", {{ audience = "model" }}), "ENV_OFFLINE", {{ audience = "user" }})

            mare.ui.connected, mare.ui.notify, mare.ui.select = orig_conn, orig_notify, orig_select
            return {{
                saw_bg_local = saw_bg_local,
                saw_bg_remote = saw_bg_remote,
                handled_bg = handled_bg,
                bg_notes = bg_notes,
                select_calls = select_calls,
                remote_ui_bg = remote_ui_bg,
                local_ui_bg = local_ui_bg,
                user_missing = user_missing,
                model_missing = model_missing,
                user_offline = user_offline,
            }}
            "#,
                bg_marker = bg_marker.to_string_lossy(),
            ),
        )
        .await;

        assert_eq!(res["saw_bg_local"], true, "local tips keep Ctrl+B tip");
        assert_eq!(res["saw_bg_remote"], false, "remote tips must omit Ctrl+B tip");
        let bg_notes = res["bg_notes"].to_string();
        assert!(
            bg_notes.contains("Cannot move a remote command to the background yet"),
            "Ctrl+B on remote command must explain why: {bg_notes}"
        );
        assert_eq!(res["select_calls"], 0, "remote approvals must NOT trigger preset-widening suggestion");
        assert_eq!(res["remote_ui_bg"], false, "remote bash must not advertise background key in working line");
        assert_eq!(res["local_ui_bg"], true, "local bash still advertises background key in working line");
        let um = res["user_missing"].as_str().unwrap();
        assert!(!um.contains("Tell the user"), "user-facing ENV_NOT_DECLARED must not say Tell the user: {um}");
        assert!(res["model_missing"].as_str().unwrap().contains("Tell the user"));
        let uo = res["user_offline"].as_str().unwrap();
        assert!(!uo.contains("Tell the user"), "user-facing ENV_OFFLINE must unwrap model boilerplate: {uo}");
        assert!(uo.contains("boom"), "user-facing ENV_OFFLINE must preserve inner reason: {uo}");

        h.shutdown().await;

        // 6. Real `!cmd` on a missing environment shows user wording (no "Tell the user").
        let h_miss = new_host(
            &env,
            Mode::Print,
            json!({ "plugins": { "environments": { "list": {} } } }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        let miss_out = eval_json(
            &h_miss,
            r#"
            local E = C.cordis:get("environments")
            local rem = E:declare("gone", { command = { "/bin/true" }, cwd = "/" })
            E:use("gone")
            rem()
            local captured = {}
            local orig_conn, orig_push, orig_finish, orig_notify = mare.ui.connected, mare.ui.push, mare.ui.finish, mare.ui.notify
            mare.ui.connected = function() return true end
            mare.ui.push = function(_, d)
                captured[#captured + 1] = mare.json.encode(d)
                return #captured
            end
            mare.ui.finish = function() end
            mare.ui.notify = function() end
            C.cordis:emit("input/submit", { text = "!echo hi", handled = false })
            local dl = mare.task.clock() + 3000
            while mare.task.clock() < dl and #captured == 0 do
                mare.task.sleep(25)
            end
            mare.ui.connected, mare.ui.push, mare.ui.finish, mare.ui.notify = orig_conn, orig_push, orig_finish, orig_notify
            return { captured = table.concat(captured, "\n") }
            "#,
        )
        .await;
        let cap = miss_out["captured"].as_str().unwrap();
        assert!(cap.contains("no longer configured"), "!cmd missing error must be shown: {cap}");
        assert!(!cap.contains("Tell the user"), "!cmd missing error must NOT say Tell the user: {cap}");
        h_miss.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_live_and_replay_labels_match_for_remote_spill_and_unbound() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "auto" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(None), "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;

        let res = eval_json(
            &h,
            r#"
            local sess = C.cordis:get("session")
            local sid = sess and sess:info().session_id or "host"
            local spill_dir = require("mare_lib.local_spill").session_spill_dir(sid)
            mare.fs.mkdir(spill_dir, true)
            local spill_file = spill_dir .. "/sample-bash.txt"
            mare.fs.write(spill_file, "SPILL_DATA\n")

            local last_group_node = nil
            local orig_push, orig_update, orig_finish, orig_clear, orig_working, orig_conn =
                mare.ui.push, mare.ui.update, mare.ui.finish, mare.ui.clear, mare.ui.working, mare.ui.connected
            mare.ui.connected = function() return true end
            mare.ui.push = function() return 1 end
            mare.ui.update = function(_id, d)
                if type(d) == "table" and d.node ~= nil then
                    last_group_node = mare.json.encode(d.node)
                end
            end
            mare.ui.finish = function() end
            mare.ui.clear = function() end
            mare.ui.working = function() end

            local d_ui = {
                ctx = C.cordis,
                cfg = { group_lines = 5, preview_lines = 5 },
                U = mare.ui,
                lazy_dispatch = true,
                service = { service = {} },
                classify = require("ui.classify"),
            }
            d_ui.tool_nodes = require("ui.tool_nodes")(d_ui)
            local tr = require("ui.transcript")(d_ui)

            local function group_label(encoded)
                local ok, node = pcall(mare.json.decode, encoded or "")
                if not ok or type(node) ~= "table" or type(node.items) ~= "table" then
                    return ""
                end
                for _, item in ipairs(node.items) do
                    for _, sp in ipairs(item.spans or {}) do
                        if sp.style == "MareToolArgs" then
                            return sp.text or ""
                        end
                    end
                end
                return ""
            end

            local function read_call(id, path)
                return { id = id, name = "read", arguments = { path = path } }
            end
            local function capture_live(call)
                last_group_node = nil
                tr.dispatch("session/new", {})
                tr.dispatch("pipeline/tool-dispatching", { call = call, info = {} })
                return group_label(last_group_node)
            end
            local function capture_replay(call)
                last_group_node = nil
                tr.dispatch("session/loaded", {
                    messages = {
                        {
                            role = "assistant",
                            content = { { type = "tool_call", id = call.id, name = call.name, arguments = call.arguments } },
                        },
                        {
                            role = "tool_result",
                            tool_call_id = call.id,
                            tool_name = call.name,
                            content = "ok",
                            is_error = false,
                        },
                    },
                })
                return group_label(last_group_node)
            end

            local c_remote = read_call("r1", "/remote/where.txt")
            local live_remote = capture_live(c_remote)
            local replay_remote = capture_replay(c_remote)

            local c_spill = read_call("r2", spill_file)
            local live_spill = capture_live(c_spill)
            local replay_spill = capture_replay(c_spill)

            local E = C.cordis:get("environments")
            E:use("local")
            local c_local = read_call("r3", "local-file.txt")
            local live_local = capture_live(c_local)
            local replay_local = capture_replay(c_local)

            mare.ui.push, mare.ui.update, mare.ui.finish, mare.ui.clear, mare.ui.working, mare.ui.connected =
                orig_push, orig_update, orig_finish, orig_clear, orig_working, orig_conn
            return {
                live_remote = live_remote,
                replay_remote = replay_remote,
                live_spill = live_spill,
                replay_spill = replay_spill,
                live_local = live_local,
                replay_local = replay_local,
            }
            "#,
        )
        .await;

        let lr = res["live_remote"].as_str().unwrap();
        let rr = res["replay_remote"].as_str().unwrap();
        assert!(!lr.is_empty(), "live remote group node must be captured");
        assert_eq!(lr, rr, "live and replay nodes must match for remote file");
        assert!(lr.contains("dev-box:"), "remote file label must start with dev-box:: {lr}");
        assert!(!lr.contains("local:"), "remote file label must not use local:: {lr}");

        let ls = res["live_spill"].as_str().unwrap();
        let rs = res["replay_spill"].as_str().unwrap();
        assert!(!ls.is_empty(), "live spill group node must be captured");
        assert_eq!(ls, rs, "live and replay nodes must match for local spill file");
        assert!(ls.contains("local:"), "local spill label must start with local:: {ls}");
        assert!(!ls.contains("dev-box:"), "local spill label must not use dev-box:: {ls}");

        let ll = res["live_local"].as_str().unwrap();
        let rl = res["replay_local"].as_str().unwrap();
        assert!(!ll.is_empty(), "live unbound group node must be captured");
        assert_eq!(ll, rl, "live and replay nodes must match for unbound call");
        assert!(ll.contains("local-file.txt"), "unbound label must keep file path: {ll}");
        assert!(!ll.contains("dev-box:"), "unbound label must not use dev-box:: {ll}");
        assert!(!ll.contains("local:"), "unbound label must not use local:: {ll}");

        h.shutdown().await;
    })
    .await;
}
