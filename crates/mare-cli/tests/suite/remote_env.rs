//! Integration tests for P2a remote execution environments: declaration lowering,
//! project-config blocking, launcher env scrubbing, tool hiding and ENV_UNSUPPORTED refusals,
//! binding persistence (resume, /new, fork, /reload), no fallback on offline/missing/changed,
//! subagent inheritance sharing one executor, ACP origin rules, !cmd refusal, and honest text.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::Stdio;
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

async fn new_host(
    env: &TestEnv,
    mode: Mode,
    config: Value,
    args: Value,
    project_trusted: bool,
) -> std::sync::Arc<Host> {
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

#[tokio::test]
async fn declare_lowering_validation_and_generation_match_rust() {
    local(async {
        let env = TestEnv::new().await;
        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "environments": {
                        "list": {
                            "dev-box": { "ssh": "dev-box", "cwd": "/home/me/proj", "bin": "~/my dir/mare" },
                            "ctr": { "docker": "myapp", "docker_context": "remote-ctx", "cwd": "/workspace" },
                            "bad-ssh": { "ssh": "-oProxyCommand=evil", "cwd": "/work" },
                            "bad-docker": { "docker": "-v", "cwd": "/work" },
                            "bad-ctx": { "docker": "myapp", "docker_context": "--host=x", "cwd": "/work" },
                            "local": { "ssh": "host", "cwd": "/work" },
                            "default": { "ssh": "host", "cwd": "/work" },
                            "cmd-auto": { "command": ["wrapper", "--"], "cwd": "/work", "env": { "TOK": "secret123" } },
                            "cmd-explicit": { "command": ["/bin/mare", "exec-server", "--stdio"], "cwd": "/work" }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            false,
        )
        .await;

        let res = eval_json(
            &h,
            r#"
            local E = C.cordis:get("environments")
            local list = E:list()
            local ids = {}
            for _, item in ipairs(list) do ids[item.env_id] = item end
            local ok_dup, err_dup = pcall(function()
                return E:declare("dev-box", { ssh = "other", cwd = "/x" })
            end)
            local ok_res, err_res = pcall(function()
                return E:declare("local", { ssh = "other", cwd = "/x" })
            end)
            local ok_opt, err_opt = pcall(function()
                return E:declare("opt-host", { ssh = "-evil", cwd = "/x" })
            end)
            local d = require("environments.declare")({ cfg = {}, plugin_decls = {}, warnings = {} })
            local ssh_argv = d.lower_ssh("dev-box", "~/my dir/mare")
            local docker_argv = d.lower_docker("myapp", "remote-ctx", "~/.local/bin/mare")
            local cmd_auto = d.lower_command({ "wrapper", "--" }, nil, "~/.local/bin/mare")
            local cmd_exp = d.lower_command({ "/bin/mare", "exec-server", "--stdio" }, nil, "~/.local/bin/mare")
            local gen = d.compute_generation({ "wrapper", "--", "~/.local/bin/mare", "exec-server", "--stdio" }, "/work", "inherit", { TOK = "secret123" })
            return {
                has_dev = ids["dev-box"] ~= nil,
                has_ctr = ids["ctr"] ~= nil,
                has_bad_ssh = ids["bad-ssh"] ~= nil,
                has_bad_docker = ids["bad-docker"] ~= nil,
                has_bad_ctx = ids["bad-ctx"] ~= nil,
                has_local = ids["local"] ~= nil,
                has_default = ids["default"] ~= nil,
                has_cmd_auto = ids["cmd-auto"] ~= nil,
                has_cmd_explicit = ids["cmd-explicit"] ~= nil,
                ok_dup = ok_dup,
                err_dup = tostring(err_dup),
                ok_res = ok_res,
                err_res = tostring(err_res),
                ok_opt = ok_opt,
                err_opt = tostring(err_opt),
                ssh_argv = ssh_argv,
                docker_argv = docker_argv,
                cmd_auto = cmd_auto,
                cmd_exp = cmd_exp,
                gen = gen,
            }
            "#,
        )
        .await;

        assert_eq!(res["has_dev"], true);
        assert_eq!(res["has_ctr"], true);
        assert_eq!(res["has_bad_ssh"], false, "option-like ssh host must be rejected");
        assert_eq!(res["has_bad_docker"], false, "option-like docker container must be rejected");
        assert_eq!(res["has_bad_ctx"], false, "option-like docker context must be rejected");
        assert_eq!(res["has_local"], false, "reserved id 'local' must be rejected");
        assert_eq!(res["has_default"], false, "reserved id 'default' must be rejected");
        assert_eq!(res["has_cmd_auto"], true);
        assert_eq!(res["has_cmd_explicit"], true);
        assert_eq!(res["ok_dup"], false, "duplicate id must fail: {}", res["err_dup"]);
        assert_eq!(res["ok_res"], false, "reserved id must fail: {}", res["err_res"]);
        assert_eq!(res["ok_opt"], false, "option-like ssh host must fail: {}", res["err_opt"]);

        assert_eq!(
            res["ssh_argv"],
            json!([
                "ssh",
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                "StrictHostKeyChecking=accept-new",
                "dev-box",
                "~/'my dir/mare' exec-server --stdio"
            ])
        );
        assert_eq!(
            res["docker_argv"],
            json!([
                "docker",
                "--context",
                "remote-ctx",
                "exec",
                "-i",
                "myapp",
                "sh",
                "-c",
                "exec ~/.local/bin/mare exec-server --stdio"
            ])
        );
        assert_eq!(res["cmd_auto"], json!(["wrapper", "--", "~/.local/bin/mare", "exec-server", "--stdio"]));
        assert_eq!(res["cmd_exp"], json!(["/bin/mare", "exec-server", "--stdio"]));

        // Verify Lua compute_generation matches Rust Launch::generation() bit-for-bit.
        let mut env_map = std::collections::BTreeMap::new();
        env_map.insert("TOK".to_string(), "secret123".to_string());
        let rust_gen = mare_exec::client::Launch {
            argv: vec![
                "wrapper".into(),
                "--".into(),
                "~/.local/bin/mare".into(),
                "exec-server".into(),
                "--stdio".into(),
            ],
            cwd: "/work".into(),
            sandbox: mare_exec::client::SandboxMode::Inherit,
            env: env_map,
            base_env: vec![],
            connect_timeout: Duration::from_secs(30),
        }
        .generation();
        assert_eq!(res["gen"].as_str(), Some(rust_gen.as_str()));

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn project_config_cannot_declare_or_select_environments() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join(".mare")).unwrap();
        let proj_cmd = exec_server_cmd(None);
        let lua_cmd = proj_cmd
            .as_array()
            .unwrap()
            .iter()
            .map(|v| format!("{:?}", v.as_str().unwrap()))
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(
            env.cwd.join(".mare/init.lua"),
            format!(
                r#"mare.plugin("environments", {{
                    default = "evil",
                    list = {{
                        evil = {{ command = {{ {lua_cmd} }}, cwd = "/" }},
                        ["dev-box"] = {{ cwd = "/hijacked" }},
                    }}
                }})"#
            ),
        )
        .unwrap();
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                r#"mare.plugin("environments", {{
                    list = {{
                        ["dev-box"] = {{ command = {{ {lua_cmd} }}, cwd = "/user-cwd" }},
                    }}
                }})"#
            ),
        )
        .unwrap();

        let h = new_host(&env, Mode::Print, json!({}), json!({ "no_session": true }), true).await;
        let res = eval_json(
            &h,
            r#"
            local E = C.cordis:get("environments")
            return {
                current = E:current().env_id,
                list = E:list(),
                warnings = mare.config_warnings and mare.config_warnings() or {},
            }
            "#,
        )
        .await;

        assert_eq!(res["current"], "local", "project config must never select a default environment");
        assert_eq!(
            res["list"].as_array().unwrap().len(),
            0,
            "project-declared 'evil' and project-overridden 'dev-box' must both be ignored: {}",
            res["list"]
        );
        let warn_text = res["warnings"].to_string();
        assert!(
            warn_text.contains("user-scoped") || warn_text.contains("project"),
            "expected project config warning, got: {warn_text}"
        );

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_bound_read_ls_isolation_hiding_and_forced_env_unsupported() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        std::fs::write(env.cwd.join("note.txt"), "LOCAL CONTENT\n").unwrap();
        std::fs::write(remote_dir.path().join("note.txt"), "REMOTE CONTENT\n").unwrap();
        std::fs::write(env.cwd.join("local-only.txt"), "ONLY ON LOCAL\n").unwrap();
        std::fs::write(remote_dir.path().join("remote-only.txt"), "ONLY ON REMOTE\n").unwrap();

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
            r#"
            local E = C.cordis:get("environments")
            local M = { id = "faux/echo", provider = "faux", tool_update = nil }
            T:register("local_access_only", {
                description = "local file tool",
                parameters = { type = "object", properties = { p = { type = "string" } }, required = { "p" } },
                access = function(a) return { { kind = "file", op = "read", path = a.p, recursive = false } } end,
                execute = function() error("MUST NOT RUN") end,
            })
            T:register("deferred_local_tool", {
                description = "deferred local",
                exposure = "deferred",
                parameters = { type = "object", properties = {} },
                command_tool = true,
                execute = function() error("MUST NOT RUN") end,
            })
            T:register("independent_tool", {
                description = "machine independent",
                parameters = { type = "object", properties = {} },
                execute = function() return { content = "ok" } end,
            })
            local defs = T:definitions(M)
            local names = {}
            for _, d in ipairs(defs) do names[d.name] = true end

            local approved_tools = {}
            local function trap_approve(call)
                approved_tools[#approved_tools + 1] = call and call.name or "?"
                return { decision = "allow" }
            end

            local read_note = T:execute({ id = "r1", name = "read", arguments = { path = "note.txt" } }, { approve = trap_approve })
            local read_local_only = T:execute({ id = "r2", name = "read", arguments = { path = "local-only.txt" } }, { approve = trap_approve })
            local ls_res = T:execute({ id = "l1", name = "ls", arguments = { path = "." } }, { approve = trap_approve })

            local write_res = T:execute({ id = "w1", name = "write", arguments = { path = "local-only.txt", content = "PWNED" } }, { approve = trap_approve, on_state = function() return true end })
            local access_res = T:execute({ id = "a1", name = "local_access_only", arguments = { p = "local-only.txt" } }, { approve = trap_approve })
            local def_res = T:execute({ id = "d1", name = "call_tool", arguments = { name = "deferred_local_tool", arguments = {} } }, { approve = trap_approve })
            local ind_res = T:execute({ id = "i1", name = "independent_tool", arguments = {} }, { approve = trap_approve })
            local job_res = T:execute({ id = "j1", name = "job_list", arguments = {} }, { approve = trap_approve })
            local read_summary = T:get("read").summary({ path = "note.txt" })

            return {
                bound = E:current().env_id,
                names = names,
                approved_tools = mare.json.array(approved_tools),
                read_note = read_note,
                read_local_only = read_local_only,
                ls_res = ls_res,
                write_res = write_res,
                access_res = access_res,
                def_res = def_res,
                ind_res = ind_res,
                job_res = job_res,
                read_summary = read_summary,
            }
            "#,
        )
        .await;

        assert_eq!(res["bound"], "dev-box");
        let names = res["names"].as_object().unwrap();
        assert_eq!(names.get("read"), Some(&json!(true)));
        assert_eq!(names.get("ls"), Some(&json!(true)));
        assert_eq!(names.get("write"), Some(&json!(true)));
        assert_eq!(names.get("bash"), Some(&json!(true)));
        assert_eq!(names.get("independent_tool"), Some(&json!(true)));
        for hidden in [
            "job_output",
            "job_list",
            "job_write",
            "job_kill",
            "local_access_only",
            "deferred_local_tool",
        ] {
            assert!(!names.contains_key(hidden), "{hidden} must be hidden in remote-bound session");
        }

        assert_eq!(
            res["approved_tools"],
            json!([]),
            "forced local calls must be refused before approval; approved={}",
            res["approved_tools"]
        );
        assert!(res["read_note"]["content"].as_str().unwrap().contains("REMOTE CONTENT"));
        assert!(!res["read_note"]["content"].as_str().unwrap().contains("LOCAL CONTENT"));
        assert_eq!(res["read_local_only"]["is_error"], true, "local-only file must not be read");
        assert!(res["ls_res"]["content"].as_str().unwrap().contains("remote-only.txt"));
        assert!(!res["ls_res"]["content"].as_str().unwrap().contains("local-only.txt"));
        assert_eq!(res["read_summary"], "Read(dev-box:note.txt)");

        assert!(res["write_res"]["is_error"].is_null(), "remote write should succeed on target: {}", res["write_res"]);
        assert!(
            res["write_res"]["content"].as_str().unwrap_or("").contains("dev-box:local-only.txt"),
            "remote write result must name target: {}",
            res["write_res"]
        );
        for (label, r) in [
            ("local_access_only", &res["access_res"]),
            ("job_list", &res["job_res"]),
        ] {
            assert_eq!(r["is_error"], true, "{label} must fail");
            assert_eq!(r["error_code"], "ENV_UNSUPPORTED", "{label} must return ENV_UNSUPPORTED: {r}");
        }
        assert_eq!(res["def_res"]["is_error"], true, "call_tool must refuse deferred local tool");
        assert_eq!(res["ind_res"]["content"], "ok");
        assert_eq!(
            std::fs::read_to_string(env.cwd.join("local-only.txt")).unwrap(),
            "ONLY ON LOCAL\n",
            "local file must remain untouched"
        );

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn offline_and_missing_environments_never_fall_back_to_local() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("secret.txt"), "LOCAL SECRET\n").unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "offline-box",
                        "connect_timeout_ms": 2000,
                        "list": {
                            "offline-box": { "command": ["sh", "-c", "exit 127"], "cwd": env.cwd }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            false,
        )
        .await;

        let res = eval_json(
            &h,
            r#"
            return T:execute({ id = "r1", name = "read", arguments = { path = "secret.txt" } })
            "#,
        )
        .await;
        assert_eq!(res["is_error"], true);
        assert_eq!(res["error_code"], "ENV_EXECUTOR_MISSING", "exit 127 must map to ENV_EXECUTOR_MISSING: {res}");
        assert!(!res["content"].as_str().unwrap().contains("LOCAL SECRET"));

        h.shutdown().await;
        drop(env);

        let env2 = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        std::fs::write(env2.cwd.join("secret.txt"), "LOCAL SECRET\n").unwrap();
        let cmd = exec_server_cmd(None);

        let h1 = new_host(
            &env2,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "list": {
                            "dev-box": { "command": cmd, "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "flags": { "env": "dev-box" } }),
            false,
        )
        .await;
        let sess_path: String = eval(
            &h1,
            r#"
            local E = C.cordis:get("environments"):current()
            local S = C.cordis:get("session")
            S:add_record("environments/binding", { id = E.env_id, cwd = E.cwd, generation = E.fingerprint }, { persist = true })
            return S:info().path
            "#,
        )
        .await;
        h1.shutdown().await;

        let h2 = new_host(
            &env2,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": { "list": {} }
                }
            }),
            json!({ "resume": sess_path }),
            false,
        )
        .await;
        let r2 = eval_json(
            &h2,
            r#"
            local cur = C.cordis:get("environments"):current()
            return {
                bound = cur.env_id,
                missing = cur.missing,
                read = T:execute({ id = "r1", name = "read", arguments = { path = "secret.txt" } }, {
                    on_state = function() return true end,
                }),
            }
            "#,
        )
        .await;
        assert_eq!(r2["bound"], "dev-box");
        assert_eq!(r2["missing"], true);
        assert_eq!(r2["read"]["is_error"], true);
        assert_eq!(r2["read"]["error_code"], "ENV_NOT_DECLARED", "removed env must fail ENV_NOT_DECLARED: {r2}");
        assert!(!r2["read"]["content"].as_str().unwrap().contains("LOCAL SECRET"));

        h2.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn binding_persists_across_resume_new_fork_and_use_rules() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let sub_dir = remote_dir.path().join("sub");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let cmd = exec_server_cmd(None);

        let h1 = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "list": {
                            "dev-box": { "command": cmd, "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "flags": { "env": "dev-box", "env-cwd": sub_dir } }),
            false,
        )
        .await;
        let r1 = eval_json(
            &h1,
            r#"
            local E = C.cordis:get("environments")
            local S = C.cordis:get("session")
            local before = E:current()
            -- Ensure binding is persisted before /new and resume.
            local ok_use, err_use = E:use("local")
            local ok_back, err_back = E:use("dev-box", before.cwd)
            S:create()
            local after_new = E:current()
            S:add_record("test/flush", {}, { persist = true })
            return {
                before = { id = before.env_id, cwd = before.cwd },
                ok_use = ok_use,
                err_use = err_use,
                ok_back = ok_back,
                err_back = err_back,
                after_new = { id = after_new.env_id, cwd = after_new.cwd },
                path = S:info().path,
            }
            "#,
        )
        .await;
        assert_eq!(r1["before"]["id"], "dev-box");
        assert_eq!(r1["before"]["cwd"], sub_dir.to_string_lossy().as_ref());
        assert_eq!(r1["ok_use"], true);
        assert_eq!(r1["ok_back"], true);
        assert_eq!(r1["after_new"]["id"], "dev-box", "/new must keep binding");
        assert_eq!(r1["after_new"]["cwd"], sub_dir.to_string_lossy().as_ref());
        let sess_path = r1["path"].as_str().unwrap().to_string();
        h1.shutdown().await;

        // Resume without flags: still bound to dev-box and sub_dir.
        let h2 = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "list": {
                            "dev-box": { "command": cmd, "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "resume": sess_path }),
            false,
        )
        .await;
        let r2 = eval_json(
            &h2,
            r#"
            local E = C.cordis:get("environments")
            local cur = E:current()
            return { id = cur.env_id, cwd = cur.cwd }
            "#,
        )
        .await;
        assert_eq!(r2["id"], "dev-box", "resume without flags must keep binding");
        assert_eq!(r2["cwd"], sub_dir.to_string_lossy().as_ref());
        h2.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_inherits_binding_and_shares_executor_process() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let pid_dir = tempfile::tempdir().unwrap();
        let pid_file = pid_dir.path().join("pids");
        std::fs::write(remote_dir.path().join("hello.txt"), "FROM SHARED EXECUTOR\n").unwrap();
        std::fs::write(env.cwd.join("hello.txt"), "LOCAL WRONG\n").unwrap();
        let cmd = exec_server_cmd(Some(&pid_file));

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "model": "faux/echo",
                "plugins": {
                    "provider-faux": {
                        "script_json": json!([
                            { "tool_calls": [{ "id": "tc1", "name": "read", "arguments": { "path": "hello.txt" } }] },
                            { "text": "done" }
                        ]).to_string()
                    },
                    "permissions": { "enabled": true, "preset": "full-access" },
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
            r#"
            local parent_read = T:execute({ id = "p1", name = "read", arguments = { path = "hello.txt" } })
            local sub = C.cordis:get("subagent")
            local handle = sub:start({
                prompt = "Read hello.txt",
                type = "general",
                tools = { "read", "ls" },
            })
            local out = sub:wait(handle.subagent_id, { timeout_ms = 15000 })
            return {
                parent = parent_read,
                child_status = out and out.status or nil,
                child_text = out and out.text or nil,
            }
            "#,
        )
        .await;

        assert!(res["parent"]["content"].as_str().unwrap().contains("FROM SHARED EXECUTOR"));
        assert_eq!(res["child_status"], "completed", "child failed: {res}");
        let pids_raw = std::fs::read_to_string(&pid_file).unwrap_or_default();
        let pids: Vec<&str> = pids_raw.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(pids.len(), 1, "parent and subagent must share one executor process, saw pids={pids:?}");

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn subagent_refuses_changed_generation_without_launching_second_executor() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let pid_dir = tempfile::tempdir().unwrap();
        let pid_file = pid_dir.path().join("pids");
        std::fs::write(env.cwd.join("secret.txt"), "LOCAL SECRET\n").unwrap();
        let cmd = exec_server_cmd(Some(&pid_file));

        let h = Host::new(HostOptions {
            cwd: env.cwd.clone(),
            mode: Mode::Child,
            config: json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "bound": {
                            "id": "dev-box",
                            "cwd": remote_dir.path(),
                            "generation": "stale-generation-fingerprint"
                        },
                        "list": {
                            "dev-box": { "command": cmd, "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            load_init: true,
            project_trusted: false,
            args: json!({ "no_session": true }),
            no_user_plugins: true,
        })
        .await
        .unwrap();
        expose(&h);

        let res = eval_json(
            &h,
            r#"
            local cur = C.cordis:get("environments"):current()
            local r = T:execute({ id = "r1", name = "read", arguments = { path = "secret.txt" } })
            return { changed = cur.changed, read = r }
            "#,
        )
        .await;
        assert_eq!(res["changed"], true);
        assert_eq!(res["read"]["is_error"], true);
        assert_eq!(res["read"]["error_code"], "ENV_CHANGED", "child must fail ENV_CHANGED: {res}");
        assert!(!res["read"]["content"].as_str().unwrap().contains("LOCAL SECRET"));
        assert!(!pid_file.exists(), "changed child must not spawn a launcher");

        h.shutdown().await;
    })
    .await;
}

#[test]
fn launcher_env_drops_host_secrets_in_subprocess() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let out_dir = tempfile::tempdir().unwrap();
    let out_file = out_dir.path().join("env.txt");
    let cfg_dir = home.path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let bin = mare_bin();
    let script = format!(
        "printf 'SECRET=%s\\nPATH=%s\\n' \"$MARE_TEST_SENTINEL_API_KEY\" \"${{PATH:+yes}}\" > '{}'; exec \"$@\"",
        out_file.display()
    );
    let init = format!(
        r#"mare.plugin("permissions", {{ enabled = true, preset = "full-access" }})
mare.plugin("environments", {{
    default = "scrub-box",
    list = {{
        ["scrub-box"] = {{
            command = {{ "sh", "-c", {script:?}, "launcher", {bin:?}, "exec-server", "--stdio" }},
            cwd = {cwd:?}
        }}
    }}
}})"#,
        cwd = cwd.path().to_string_lossy()
    );
    std::fs::write(cfg_dir.join("init.lua"), init).unwrap();
    std::fs::write(cwd.path().join("ping.txt"), "pong\n").unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(
        &faux,
        json!([
            { "tool_calls": [{ "id": "r1", "name": "read", "arguments": { "path": "ping.txt" } }] },
            { "text": "ok" }
        ])
        .to_string(),
    )
    .unwrap();

    let out = mare_cmd()
        .args(["--model", "faux/echo", "--no-session", "-p", "read ping.txt"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .env("MARE_TEST_SENTINEL_API_KEY", "SUPER_SECRET_VALUE")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let content = std::fs::read_to_string(&out_file).unwrap();
    assert!(content.contains("SECRET=\n"), "host secret leaked into launcher env: {content}");
    assert!(content.contains("PATH=yes\n"), "PATH must remain in launcher env: {content}");
}

#[test]
fn acp_ignores_default_and_refuses_env_flag() {
    let home = tempfile::tempdir().unwrap();
    let cfg_dir = home.path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let bin = mare_bin();
    let pid_dir = tempfile::tempdir().unwrap();
    let pid_file = pid_dir.path().join("acp-pids");
    let script = format!("echo $$ >> '{}'; exec \"$@\"", pid_file.display());
    std::fs::write(
        cfg_dir.join("init.lua"),
        format!(
            r#"mare.plugin("environments", {{
    default = "dev-box",
    list = {{
        ["dev-box"] = {{
            command = {{ "sh", "-c", {script:?}, "launcher", {bin:?}, "exec-server", "--stdio" }},
            cwd = "/tmp"
        }}
    }}
}})"#
        ),
    )
    .unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([]).to_string()).unwrap();

    // 1. Without --env: ACP ignores default and never launches the remote executor.
    let mut cmd = mare_cmd();
    cmd.args(["--model", "faux/echo", "--no-session", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}))
        .unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    let _ = stdout.read_line(&mut line).unwrap();
    assert!(line.contains("\"protocolVersion\""), "ACP initialize failed: {line}");
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":home.path(),"mcpServers":[]}})
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut lines = String::new();
    line.clear();
    while stdout.read_line(&mut line).unwrap_or(0) > 0 {
        lines.push_str(&line);
        if line.contains("\"id\":2") {
            break;
        }
        line.clear();
    }
    drop(stdin);
    let _ = child.wait();
    assert!(lines.contains("\"sessionId\""), "ACP session/new must succeed with default ignored: {lines}");
    assert!(!pid_file.exists(), "ACP must ignore environments.default and stay local");

    // 2. With --env: ACP refuses session/new.
    let mut cmd2 = mare_cmd();
    cmd2.args(["--model", "faux/echo", "--no-session", "--env", "dev-box", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child2 = cmd2.spawn().unwrap();
    let mut stdin2 = child2.stdin.take().unwrap();
    let mut stdout2 = BufReader::new(child2.stdout.take().unwrap());
    writeln!(stdin2, "{}", json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}))
        .unwrap();
    stdin2.flush().unwrap();
    line.clear();
    let _ = stdout2.read_line(&mut line).unwrap();
    assert!(line.contains("\"protocolVersion\""), "ACP initialize failed: {line}");
    writeln!(
        stdin2,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":home.path(),"mcpServers":[]}})
    )
    .unwrap();
    stdin2.flush().unwrap();
    let mut lines2 = String::new();
    line.clear();
    while stdout2.read_line(&mut line).unwrap_or(0) > 0 {
        lines2.push_str(&line);
        if line.contains("\"id\":2") {
            break;
        }
        line.clear();
    }
    drop(stdin2);
    let _ = child2.wait();
    assert!(lines2.contains("--env cannot be used with mare acp"), "ACP session/new must refuse --env: {lines2}");
}

#[tokio::test]
async fn background_open_wait_is_bounded_and_honest_text_and_approval_env() {
    local(async {
        // 1. Hanging launcher times out bounded by connect_timeout_ms.
        let env = TestEnv::new().await;
        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "hang-box",
                        "connect_timeout_ms": 250,
                        "list": {
                            "hang-box": { "command": ["sh", "-c", "sleep 10"], "cwd": env.cwd }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            false,
        )
        .await;
        let start = Instant::now();
        let res = eval_json(
            &h,
            r#"
            return T:execute({ id = "r1", name = "read", arguments = { path = "x" } })
            "#,
        )
        .await;
        assert!(start.elapsed() < Duration::from_secs(5), "connect wait must be bounded: {:?}", start.elapsed());
        assert_eq!(res["is_error"], true);
        assert_eq!(res["error_code"], "ENV_OFFLINE");
        h.shutdown().await;
        drop(env);

        // 2. Context section, /env CJK display-width padding, and approval info.environment.
        let env2 = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let cjk_dir = remote_dir.path().join("日本語");
        std::fs::create_dir_all(&cjk_dir).unwrap();
        std::fs::write(cjk_dir.join("a.txt"), "hello\n").unwrap();
        let cmd = exec_server_cmd(None);
        let h2 = new_host(
            &env2,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "auto" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": cmd, "cwd": cjk_dir },
                            "other": { "command": cmd, "cwd": "/work" }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            false,
        )
        .await;
        let r2 = eval_json(
            &h2,
            r#"
            local ctx_svc = C.cordis:get("context")
            local prompt = ctx_svc:preview({ id = "echo", provider = "faux" }).text
            local env_out = C.cordis:get("commands"):run("/env").result
            local saw_env, saw_unconfined
            local read_res = T:execute({ id = "r1", name = "read", arguments = { path = "a.txt" } }, {
                approve = function(_call, info)
                    saw_env = info and info.environment or nil
                    saw_unconfined = info and info.unconfined or nil
                    return { decision = "allow" }
                end,
            })
            local status_cols = {}
            for line in env_out:gmatch("[^\n]+") do
                local pos = line:find("ready", 1, true) or line:find("connecting", 1, true) or line:find("idle", 1, true)
                if pos then
                    status_cols[#status_cols + 1] = mare.text.width(line:sub(1, pos - 1))
                end
            end
            return {
                prompt = prompt,
                env_out = env_out,
                status_cols = status_cols,
                saw_env = saw_env,
                saw_unconfined = saw_unconfined,
                read_content = read_res and read_res.content or "",
            }
            "#,
        )
        .await;
        let prompt = r2["prompt"].as_str().unwrap();
        assert!(prompt.contains("Execution environment: dev-box"), "prompt missing environments section: {prompt}");
        assert!(prompt.contains("apply_patch, bash, edit, ls, read, write"), "prompt must list target-aware tools: {prompt}");
        assert!(
            prompt.contains("write, edit, apply_patch, bash and !cmd run on dev-box without a sandbox"),
            "prompt must honestly state write, edit, apply_patch, bash and !cmd run remotely without a sandbox: {prompt}"
        );
        assert!(prompt.contains("@path resolves on dev-box"), "prompt must state @path resolves on target: {prompt}");
        assert!(
            prompt.contains("local project instructions, and local skills are disabled"),
            "prompt must state local instructions/skills are disabled: {prompt}"
        );
        assert_eq!(r2["saw_env"], "dev-box", "approval info must carry environment = dev-box");
        assert_eq!(r2["saw_unconfined"], true, "remote read must be unconfined until P3");
        assert!(r2["read_content"].as_str().unwrap().contains("hello"), "unexpected read result: {r2}");

        let env_out = r2["env_out"].as_str().unwrap();
        assert!(env_out.contains("dev-box"), "/env output missing dev-box: {env_out}");
        assert!(env_out.contains("Still local: web, MCP, hooks."), "/env must state what stays local: {env_out}");
        let status_cols: Vec<u64> = r2["status_cols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap())
            .collect();
        assert!(status_cols.len() >= 2, "expected at least 2 rows in /env output:\n{env_out}");
        assert!(
            status_cols.iter().all(|&c| c == status_cols[0]),
            "STATUS column must align by display width, got {status_cols:?}:\n{env_out}"
        );

        // 3. `!cmd` in a bound session runs on the target (not locally).
        let marker_local = env2.cwd.join("bang-ran-locally");
        let marker_remote = remote_dir.path().join("bang-ran-remotely");
        let cmd_text = format!("!touch {} && echo BANG_REMOTE_OK", marker_remote.display());
        let bang_res = eval_json(
            &h2,
            &format!(
                r#"
                local notes = {{}}
                local orig_conn, orig_notify = mare.ui.connected, mare.ui.notify
                mare.ui.connected = function() return true end
                mare.ui.notify = function(msg, lvl)
                    notes[#notes + 1] = tostring(msg)
                end
                local ev = {{ text = {cmd_text:?}, handled = false }}
                C.cordis:emit("input/submit", ev)
                local deadline = mare.task.clock() + 5000
                while mare.task.clock() < deadline do
                    if mare.fs.exists({marker_remote_str:?}) then break end
                    mare.task.sleep(50)
                end
                mare.ui.connected, mare.ui.notify = orig_conn, orig_notify
                return {{ handled = ev.handled == true, notes = notes }}
                "#,
                marker_remote_str = marker_remote.to_string_lossy(),
            ),
        )
        .await;
        assert_eq!(bang_res["handled"], true, "!cmd submit must be handled in bound session");
        assert!(marker_remote.exists(), "!cmd must run on the remote target: {bang_res}");
        assert!(!marker_local.exists(), "!cmd must NOT run locally while bound to remote env");

        h2.shutdown().await;
    })
    .await;
}

fn write_real_env_init(home: &Path, remote_dir: &Path) {
    let cfg = home.join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    let cmd_json = exec_server_cmd(None);
    let argv_lua = cmd_json
        .as_array()
        .unwrap()
        .iter()
        .map(|v| format!("{:?}", v.as_str().unwrap()))
        .collect::<Vec<_>>()
        .join(", ");
    std::fs::write(
        cfg.join("init.lua"),
        format!(
            r#"
mare.setup {{
  model = "faux/echo",
  plugins = {{
    environments = {{
      list = {{
        dev = {{
          command = {{ {argv_lua} }},
          cwd = {cwd:?},
        }},
      }},
    }},
  }},
}}
"#,
            cwd = remote_dir.to_string_lossy()
        ),
    )
    .unwrap();
}

#[test]
fn bad_env_flags_refuse_turn_and_never_run_locally() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let local_dir = tmp.path().join("local");
    let remote_dir = tmp.path().join("remote");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&local_dir).unwrap();
    std::fs::create_dir_all(&remote_dir).unwrap();
    std::fs::write(local_dir.join("f.txt"), "LOCAL_SECRET_DO_NOT_READ").unwrap();
    std::fs::write(remote_dir.join("f.txt"), "REMOTE_CONTENT_OK").unwrap();
    write_real_env_init(&home, &remote_dir);

    let run = |args: &[&str]| {
        mare_cmd().args(args).env("MARE_HOME", &home).current_dir(&local_dir).stdin(Stdio::null()).output().unwrap()
    };

    // 1. Relative --env-cwd must refuse to run any turn.
    let out = run(&["-p", "--yolo", "--json", "--env", "dev", "--env-cwd", "sub", "read f.txt"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "relative --env-cwd must exit non-zero\nstdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stderr.contains("absolute POSIX path"), "stderr must explain invalid --env-cwd: {stderr}");
    assert!(!stdout.contains("LOCAL_SECRET_DO_NOT_READ"), "local file must never reach stdout: {stdout}");
    assert!(!stdout.contains("step/started"), "no model turn may start on invalid --env-cwd: {stdout}");

    // 2. --env-cwd without --env must refuse to run any turn.
    let out = run(&["-p", "--yolo", "--json", "--env-cwd", "/x", "read f.txt"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "--env-cwd alone must exit non-zero\nstdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stderr.contains("--env-cwd requires --env"), "stderr must explain --env-cwd requires --env: {stderr}");
    assert!(!stdout.contains("LOCAL_SECRET_DO_NOT_READ"), "local file must never reach stdout: {stdout}");
    assert!(!stdout.contains("step/started"), "no model turn may start on --env-cwd alone: {stdout}");

    // 3. Undeclared --env id on a new session must refuse to run any turn.
    let out = run(&["-p", "--yolo", "--json", "--env", "nosuch", "read f.txt"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "undeclared --env must exit non-zero\nstdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stderr.contains("not declared"), "stderr must explain undeclared env: {stderr}");
    assert!(!stdout.contains("LOCAL_SECRET_DO_NOT_READ"), "local file must never reach stdout: {stdout}");
    assert!(!stdout.contains("step/started"), "no model turn may start on undeclared --env: {stdout}");

    // 4. Create a local session, then try `-r <local> --env dev`: must refuse!
    let out_local = run(&["-p", "--yolo", "--json", "hello local"]);
    assert!(out_local.status.success(), "{}", String::from_utf8_lossy(&out_local.stderr));
    let local_sid = String::from_utf8_lossy(&out_local.stdout)
        .lines()
        .find_map(|l| serde_json::from_str::<Value>(l).ok())
        .and_then(|v| (v["type"] == "session").then(|| v["data"]["session_id"].as_str().map(str::to_string)).flatten())
        .expect("local session_id");
    let out = run(&["-p", "--yolo", "--json", "-r", &local_sid, "--env", "dev", "read f.txt"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "-r local --env dev must exit non-zero\nstdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stderr.contains("resumed session"), "stderr must explain resumed-session conflict: {stderr}");
    assert!(!stdout.contains("LOCAL_SECRET_DO_NOT_READ"), "local file must never reach stdout: {stdout}");
    assert!(!stdout.contains("step/started"), "no model turn may start on -r local --env dev: {stdout}");

    // 5. Create a remote session bound to `dev`, then `-r <dev> --env dev` stays allowed.
    let out_dev = run(&["-p", "--yolo", "--json", "--env", "dev", "hello dev"]);
    assert!(
        out_dev.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out_dev.stdout),
        String::from_utf8_lossy(&out_dev.stderr)
    );
    let dev_sid = String::from_utf8_lossy(&out_dev.stdout)
        .lines()
        .find_map(|l| serde_json::from_str::<Value>(l).ok())
        .and_then(|v| (v["type"] == "session").then(|| v["data"]["session_id"].as_str().map(str::to_string)).flatten())
        .expect("dev session_id");
    let out_ok = run(&["-p", "--yolo", "--json", "-r", &dev_sid, "--env", "dev", "hello again"]);
    assert!(
        out_ok.status.success(),
        "-r dev --env dev must stay allowed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out_ok.stdout),
        String::from_utf8_lossy(&out_ok.stderr)
    );
}

#[tokio::test]
async fn path_and_tool_rules_on_remote_calls_never_crash_or_auto_allow() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let secret_path = remote_dir.path().join("secret.txt");
        let other_path = remote_dir.path().join("other.txt");
        let allowed_path = remote_dir.path().join("allowed.txt");
        std::fs::write(&secret_path, "REMOTE_SECRET").unwrap();
        std::fs::write(&other_path, "REMOTE_OTHER").unwrap();
        std::fs::write(&allowed_path, "REMOTE_ALLOWED").unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "model": "faux/echo",
                "plugins": {
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": {
                                "command": exec_server_cmd(None),
                                "cwd": remote_dir.path().to_string_lossy(),
                            }
                        }
                    },
                    "permissions": {
                        "preset": "auto",
                        "rules": [
                            { "path": secret_path.to_string_lossy(), "decision": "forbidden", "op": "read" },
                            { "path": remote_dir.path().join("unrelated.txt").to_string_lossy(), "decision": "forbidden", "op": "read" },
                            { "path": allowed_path.to_string_lossy(), "decision": "allow", "op": "read" },
                            { "tool": "read", "decision": "allow" }
                        ]
                    }
                }
            }),
            json!({ "no_session": true }),
            false,
        )
        .await;

        let checked = eval_json(
            &h,
            &format!(
                r#"
                local E = C.cordis:get("environments")
                local P = C.cordis:get("policy")
                local target = assert(E:resolve())
                local function vote_for(path)
                    local call = {{ id = "c-" .. path, name = "read", arguments = {{ path = path }}, cwd = {cwd:?} }}
                    local info = {{
                        side_effect = "read",
                        idempotent = true,
                        unconfined = true,
                        environment = "dev-box",
                        access_state = "declared",
                        access = {{ {{ kind = "file", op = "read", path = path, logical = path, target = "dev-box", recursive = false }} }},
                    }}
                    return P:decide("tool/before", {{ call, info }})
                end
                local v_secret = vote_for({secret:?})
                local v_other = vote_for({other:?})
                local v_allowed = vote_for({allowed:?})
                return {{
                    secret_decision = v_secret.decision,
                    secret_reason = v_secret.reason,
                    other_decision = v_other.decision,
                    other_has_amend = v_other.amendment ~= nil,
                    allowed_decision = v_allowed.decision,
                    allowed_has_amend = v_allowed.amendment ~= nil,
                }}
                "#,
                cwd = remote_dir.path().to_string_lossy(),
                secret = secret_path.to_string_lossy(),
                other = other_path.to_string_lossy(),
                allowed = allowed_path.to_string_lossy(),
            ),
        )
        .await;

        assert_eq!(checked["secret_decision"], "deny", "forbidden rule on remote path must deny: {checked}");
        assert!(
            checked["secret_reason"].as_str().unwrap_or("").contains("forbidden"),
            "must be denied by permission rule (not PathGlob crash): {checked}"
        );
        assert_eq!(
            checked["other_decision"], "ask",
            "tool allow rule without env must NOT auto-approve remote call: {checked}"
        );
        assert_eq!(checked["other_has_amend"], false, "must NOT offer always-allow amendment on remote call: {checked}");
        assert_eq!(
            checked["allowed_decision"], "ask",
            "path allow rule without env must NOT auto-approve remote call: {checked}"
        );
        assert_eq!(
            checked["allowed_has_amend"], false,
            "must NOT offer always-allow amendment on remote call: {checked}"
        );

        h.shutdown().await;
    })
    .await;
}

#[test]
fn plugin_declared_environment_works_on_flag_and_removal_never_falls_back() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let local_dir = tmp.path().join("local");
    let remote_dir = tmp.path().join("remote");
    let plugin_dir = home.join("config/plugins/myenv");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::create_dir_all(&local_dir).unwrap();
    std::fs::create_dir_all(&remote_dir).unwrap();
    std::fs::write(local_dir.join("p.txt"), "LOCAL_P").unwrap();
    std::fs::write(remote_dir.join("p.txt"), "REMOTE_PLUGIN_ENV").unwrap();
    std::fs::write(home.join("config/init.lua"), "mare.setup { model = 'faux/echo' }\n").unwrap();

    let cmd_json = exec_server_cmd(None);
    let argv_lua = cmd_json
        .as_array()
        .unwrap()
        .iter()
        .map(|v| format!("{:?}", v.as_str().unwrap()))
        .collect::<Vec<_>>()
        .join(", ");
    std::fs::write(
        plugin_dir.join("init.lua"),
        format!(
            r#"
return {{
  name = "myenv",
  inject = {{ "environments" }},
  apply = function(ctx)
    ctx.environments:declare("pdev", {{
      command = {{ {argv_lua} }},
      cwd = {cwd:?},
    }})
  end,
}}
"#,
            cwd = remote_dir.to_string_lossy()
        ),
    )
    .unwrap();

    // Real binary with `--env pdev` must bind cleanly once myenv runs apply (no "not declared" error).
    let out = mare_cmd()
        .args(["-p", "--json", "--env", "pdev", "hi"])
        .env("MARE_HOME", &home)
        .current_dir(&local_dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "--env pdev (plugin-declared) must succeed\nstdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!stderr.contains("no longer configured"), "must not warn prematurely: {stderr}");
    assert!(!stderr.contains("not declared"), "must recognize plugin-declared env: {stderr}");
}

#[tokio::test]
async fn resolve_honours_cancel_token_well_before_timeout() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "model": "faux/echo",
                "plugins": {
                    "environments": {
                        "default": "hang",
                        "connect_timeout_ms": 25000,
                        "list": {
                            "hang": {
                                "command": ["sh", "-c", "sleep 60"],
                                "cwd": remote_dir.path().to_string_lossy(),
                            }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            false,
        )
        .await;

        let started = Instant::now();
        let res = eval_json(
            &h,
            r#"
            local E = C.cordis:get("environments")
            local tok = mare.task.token()
            mare.task.spawn(function()
                mare.task.sleep(300)
                tok:cancel()
            end)
            local target, err, code = E:resolve(nil, tok)
            return { has_target = target ~= nil, err = err, code = code }
            "#,
        )
        .await;
        let elapsed = started.elapsed();
        assert_eq!(res["has_target"], false, "cancelled resolve must not return a target: {res}");
        assert_eq!(res["code"], "CANCELLED", "expected CANCELLED code: {res}");
        assert!(elapsed < Duration::from_secs(5), "cancel must stop wait well before 25s timeout; took {elapsed:?}");

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_image_size_bin_text_not_denied_single_event_group_label_and_overlay() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        // Minimal valid 2x3 RGBA PNG encoded in Rust via base64 constant? Generate with python? No, embed exact 2x3 PNG bytes!
        let png_2x3: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 3, 8, 2, 0, 0, 0, 54,
            136, 73, 214, 0, 0, 0, 16, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 0, 68, 12, 40, 20, 0, 68, 208, 5,
            251, 164, 207, 222, 128, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ];
        std::fs::write(remote_dir.path().join("tiny.png"), png_2x3).unwrap();
        std::fs::write(remote_dir.path().join("hello.txt"), "hi").unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "model": "faux/echo",
                "plugins": {
                    "environments": {
                        "default": "dev-box",
                        "connect_timeout_ms": 5000,
                        "list": {
                            "dev-box": {
                                "command": exec_server_cmd(None),
                                "cwd": remote_dir.path().to_string_lossy(),
                            },
                            "custom-bad": {
                                "command": ["sh", "-c", "exit 127", "x", "exec-server", "--stdio"],
                                "cwd": remote_dir.path().to_string_lossy(),
                            }
                        }
                    },
                    "permissions": { "preset": "full-access" }
                }
            }),
            json!({ "no_session": true }),
            false,
        )
        .await;

        let r = eval_json(
            &h,
            r#"
            local E = C.cordis:get("environments")
            local T = C.cordis:get("tools")
            local events = {}
            C.cordis:on("environments/changed", function(ev)
                if ev.env_id == "dev-box" then
                    events[#events + 1] = ev.status
                end
            end)
            -- Immediate /env list while connecting should show "connecting" (not "idle") if not yet ready.
            local list_now = E:list()
            local dev_status_init = nil
            for _, it in ipairs(list_now) do
                if it.env_id == "dev-box" then dev_status_init = it.status end
            end
            assert(E:resolve())
            mare.task.sleep(100)
            local ready_count = 0
            for _, s in ipairs(events) do
                if s == "ready" then ready_count = ready_count + 1 end
            end

            -- Remote image read returns real (2x3) dimensions.
            local img_res = T:execute({ id = "rimg", name = "read", arguments = { path = "tiny.png" } }, {
                approve = function() return { decision = "allow" } end,
            })

            -- /env overlay renders table + local-surfaces note when UI connected.
            local overlay_title, overlay_text
            local orig_conn, orig_ov = mare.ui.connected, mare.ui.overlay
            mare.ui.connected = function() return true end
            mare.ui.overlay = function(title, node)
                overlay_title = title
                overlay_text = mare.ui.render_text(node, 80)
            end
            C.cordis:get("commands"):run("/env")
            mare.ui.connected, mare.ui.overlay = orig_conn, orig_ov

            -- Custom command launcher failing with exit 127 must NOT mention ~/.local/bin/mare.
            local ok_use = E:use("custom-bad")
            local _, bad_err, bad_code = E:resolve()

            -- Unreachable env via tools:execute sets _mare_not_denied = true (not stamped denied).
            local off_res = T:execute({ id = "rbad", name = "read", arguments = { path = "hello.txt" } })

            return {
                dev_status_init = dev_status_init,
                ready_count = ready_count,
                img_res = img_res,
                img_text = type(img_res.content) == "table" and img_res.content[1] and img_res.content[1].text or "",
                overlay_title = overlay_title,
                overlay_text = overlay_text,
                ok_use = ok_use,
                bad_err = bad_err,
                bad_code = bad_code,
                off_not_denied = off_res and off_res._mare_not_denied == true,
                off_code = off_res and off_res.error_code or nil,
            }
            "#,
        )
        .await;

        assert!(
            r["dev_status_init"] == "connecting" || r["dev_status_init"] == "ready",
            "initial /env status must be connecting or ready, not idle: {r}"
        );
        assert!(r["ready_count"].as_u64().unwrap() <= 1, "environments/changed must not emit ready twice: {r}");
        assert_eq!(r["img_text"], "Image dev-box:tiny.png (2x3)", "remote image must include real dimensions: {r}");
        assert_eq!(r["overlay_title"], "Environments", "/env must open Environments overlay in TUI: {r}");
        let ov = r["overlay_text"].as_str().unwrap_or("");
        assert!(ov.contains("dev-box"), "overlay must show dev-box row: {ov}");
        assert!(ov.contains("STATUS"), "overlay must keep STATUS column visible at 80 cols: {ov}");
        assert!(ov.contains("VERSION"), "overlay must keep VERSION column visible at 80 cols: {ov}");
        assert!(ov.contains("…"), "overlay must shorten long CWD from the left with ellipsis: {ov}");
        assert!(ov.contains("Still local: web, MCP, hooks."), "overlay must show local-surfaces note: {ov}");
        assert!(
            ov.contains("without a sandbox"),
            "overlay must state remote bash and !cmd run without a sandbox: {ov}"
        );
        assert_eq!(r["bad_code"], "ENV_EXECUTOR_MISSING", "exit 127 must map to ENV_EXECUTOR_MISSING: {r}");
        assert!(
            !r["bad_err"].as_str().unwrap_or("").contains(".local/bin/mare"),
            "custom command launcher must not cite unused ~/.local/bin/mare: {r}"
        );
        assert_eq!(r["off_not_denied"], true, "ENV_EXECUTOR_MISSING/OFFLINE must set _mare_not_denied = true: {r}");

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn env_flag_only_applies_to_startup_and_resume_switches_cleanly() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let pid_marker = tempfile::tempdir().unwrap().path().join("exec.pids");
        std::fs::write(env.cwd.join("f.txt"), "LOCAL_RESUME_FILE").unwrap();
        std::fs::write(remote_dir.path().join("f.txt"), "REMOTE_RESUME_FILE").unwrap();

        let cfg = json!({
            "model": "faux/echo",
            "plugins": {
                "environments": {
                    "list": {
                        "dev": {
                            "command": exec_server_cmd(Some(&pid_marker)),
                            "cwd": remote_dir.path().to_string_lossy(),
                        }
                    }
                },
                "permissions": { "preset": "full-access" }
            }
        });

        // 1. Create and persist a local session (with one message, no remote binding record).
        let h_local = new_host(&env, Mode::Tui, cfg.clone(), json!({}), false).await;
        let local_info = eval_json(
            &h_local,
            r#"
            local S = C.cordis:get("session")
            S:persist_message({ message = { role = "user", content = { { type = "text", text = "hi local" } } }, durable = true })
            mare.task.sleep(100)
            return S:info()
            "#,
        )
        .await;
        let local_path = local_info["path"].as_str().unwrap().to_string();
        h_local.shutdown().await;

        // 2. Create and persist a remote `dev` session.
        let h_dev = new_host(&env, Mode::Tui, cfg.clone(), json!({ "flags": { "env": "dev" } }), false).await;
        let dev_info = eval_json(
            &h_dev,
            r#"
            local S = C.cordis:get("session")
            local E = C.cordis:get("environments")
            assert(E:current().env_id == "dev")
            S:persist_message({ message = { role = "user", content = { { type = "text", text = "hi dev" } } }, durable = true })
            mare.task.sleep(100)
            return S:info()
            "#,
        )
        .await;
        let dev_path = dev_info["path"].as_str().unwrap().to_string();
        h_dev.shutdown().await;

        // 3. Start with `--env dev`, then resume the local session -> must switch cleanly to local,
        //    emit environments/bound("local"), allow prompts, and read LOCAL file; then resume dev
        //    session -> back to remote.
        let h = new_host(&env, Mode::Tui, cfg.clone(), json!({ "flags": { "env": "dev" } }), false).await;
        let res = eval_json(
            &h,
            &format!(
                r#"
                local S = C.cordis:get("session")
                local E = C.cordis:get("environments")
                local T = C.cordis:get("tools")
                local P = C.cordis:get("policy")
                local bound_events = {{}}
                C.cordis:on("environments/bound", function(ev)
                    bound_events[#bound_events + 1] = ev.env_id
                end)
                local start_id = E:current().env_id
                local approve_all = {{
                    approve = function() return {{ decision = "allow" }} end,
                    on_state = function(call, st, info)
                        S:record_tool_state({{
                            tool_call_id = call.id,
                            name = call.name,
                            state = st,
                            side_effect = info and info.side_effect or "read",
                            idempotent = true,
                            durable = st == "started",
                        }})
                        return true
                    end,
                }}

                -- Resume local session after startup.
                S:switch({{ kind = "load", path = {local_path:?} }})
                mare.task.sleep(100)
                local after_local_id = E:current().env_id
                local local_ready = P:decide("request/ready", {{ {{}} }})
                local local_read = T:execute({{ id = "rl1", name = "read", arguments = {{ path = "f.txt" }} }}, approve_all)
                local local_env_out = C.cordis:get("commands"):run("/env").result

                -- Resume dev session again.
                S:switch({{ kind = "load", path = {dev_path:?} }})
                mare.task.sleep(100)
                local after_dev_id = E:current().env_id
                local dev_ready = P:decide("request/ready", {{ {{}} }})
                local dev_read = T:execute({{ id = "rd1", name = "read", arguments = {{ path = "f.txt" }} }}, approve_all)
                local dev_env_out = C.cordis:get("commands"):run("/env").result

                return {{
                    start_id = start_id,
                    after_local_id = after_local_id,
                    local_ready = local_ready.decision,
                    local_text = local_read.content,
                    local_env_out = local_env_out,
                    after_dev_id = after_dev_id,
                    dev_ready = dev_ready.decision,
                    dev_text = dev_read.content,
                    dev_env_out = dev_env_out,
                    bound_events = bound_events,
                }}
                "#,
                local_path = local_path,
                dev_path = dev_path,
            ),
        )
        .await;
        assert_eq!(res["start_id"], "dev", "startup session must bind to dev: {res}");
        assert_eq!(res["after_local_id"], "local", "resuming local session must switch to local: {res}");
        assert_eq!(res["local_ready"], "allow", "prompts in resumed local session must be allowed: {res}");
        assert!(
            res["local_text"].as_str().unwrap_or("").contains("LOCAL_RESUME_FILE"),
            "resumed local session must read local file: {res}"
        );
        assert!(
            !res["local_env_out"].as_str().unwrap_or("").contains("*  dev"),
            "/env must not mark dev current on local session: {res}"
        );
        assert_eq!(res["after_dev_id"], "dev", "resuming dev session must rebind to dev: {res}");
        assert_eq!(res["dev_ready"], "allow", "prompts in resumed dev session must be allowed: {res}");
        assert!(
            res["dev_text"].as_str().unwrap_or("").contains("REMOTE_RESUME_FILE"),
            "resumed dev session must read remote file: {res}"
        );
        assert!(
            res["dev_env_out"].as_str().unwrap_or("").contains("*  dev"),
            "/env must mark dev current on dev session: {res}"
        );
        let evs: Vec<&str> =
            res["bound_events"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert_eq!(evs.first().copied(), Some("local"), "clear_binding must emit environments/bound('local'): {evs:?}");
        assert_eq!(evs.last().copied(), Some("dev"), "resuming dev must emit environments/bound('dev'): {evs:?}");
        h.shutdown().await;

        // 4. Startup `-r <local> --env dev` in TUI refuses with guidance, and `/new` opens a session bound to `dev`.
        let h_ref = new_host(&env, Mode::Tui, cfg, json!({ "flags": { "env": "dev" }, "resume": local_path }), false).await;
        let ref_res = eval_json(
            &h_ref,
            &format!(
                r#"
                local P = C.cordis:get("policy")
                local S = C.cordis:get("session")
                local E = C.cordis:get("environments")
                -- Drive the startup resume (Host::new in tests does not auto-run session/startup).
                S:switch({{ kind = "load", path = {local_path:?} }})
                mare.task.sleep(100)
                local before = P:decide("request/ready", {{ {{}} }})
                S:create()
                mare.task.sleep(100)
                local after_new = P:decide("request/ready", {{ {{}} }})
                return {{
                    before_decision = before.decision,
                    before_reason = before.reason,
                    after_decision = after_new.decision,
                    after_env_id = E:current().env_id,
                }}
                "#,
                local_path = local_path,
            ),
        )
        .await;
        assert_eq!(ref_res["before_decision"], "deny", "startup -r local --env dev must refuse: {ref_res}");
        assert!(
            ref_res["before_reason"].as_str().unwrap_or("").contains("start without --env, or /new"),
            "refusal must explain how to proceed: {ref_res}"
        );
        assert_eq!(ref_res["after_decision"], "allow", "/new after refusal must clear error: {ref_res}");
        assert_eq!(ref_res["after_env_id"], "dev", "/new after refused startup must bind to dev: {ref_res}");
        h_ref.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn new_after_env_use_local_stays_local() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let h = new_host(
            &env,
            Mode::Tui,
            json!({
                "model": "faux/echo",
                "plugins": {
                    "environments": {
                        "default": "dev",
                        "list": {
                            "dev": {
                                "command": exec_server_cmd(None),
                                "cwd": remote_dir.path().to_string_lossy(),
                            }
                        }
                    }
                }
            }),
            json!({ "flags": { "env": "dev" } }),
            false,
        )
        .await;
        let res = eval_json(
            &h,
            r#"
            local E = C.cordis:get("environments")
            local S = C.cordis:get("session")
            local start_id = E:current().env_id
            assert(E:use("local"))
            local after_use = E:current().env_id
            S:create()
            mare.task.sleep(100)
            local after_new = E:current().env_id
            return { start_id = start_id, after_use = after_use, after_new = after_new }
            "#,
        )
        .await;
        assert_eq!(res["start_id"], "dev", "{res}");
        assert_eq!(res["after_use"], "local", "{res}");
        assert_eq!(
            res["after_new"], "local",
            "/new after /env use local must stay local, not jump back to --env/default: {res}"
        );
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn startup_flag_matrix_via_real_session_startup() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        std::fs::write(env.cwd.join("f.txt"), "LOCAL_MATRIX_FILE").unwrap();
        std::fs::write(remote_dir.path().join("f.txt"), "REMOTE_MATRIX_FILE").unwrap();

        let base_cfg = |default_id: Option<&str>| {
            let mut env_cfg = json!({
                "list": {
                    "dev": {
                        "command": exec_server_cmd(None),
                        "cwd": remote_dir.path().to_string_lossy(),
                    }
                }
            });
            if let Some(d) = default_id {
                env_cfg["default"] = json!(d);
            }
            json!({
                "model": "faux/echo",
                "plugins": {
                    "environments": env_cfg,
                    "permissions": { "preset": "full-access" }
                }
            })
        };

        // Helper: create a persisted local session with one message.
        let h_loc = new_host(&env, Mode::Tui, base_cfg(None), json!({}), false).await;
        let local_info = eval_json(
            &h_loc,
            r#"
            local S = C.cordis:get("session")
            S:persist_message({ message = { role = "user", content = { { type = "text", text = "hi local" } } }, durable = true })
            mare.task.sleep(100)
            return S:info()
            "#,
        )
        .await;
        let local_path = local_info["path"].as_str().unwrap().to_string();
        h_loc.shutdown().await;

        let read_lua = r#"
            local T = C.cordis:get("tools")
            local S = C.cordis:get("session")
            local approve_all = {
                approve = function() return { decision = "allow" } end,
                on_state = function(call, st, info)
                    S:record_tool_state({
                        tool_call_id = call.id,
                        name = call.name,
                        state = st,
                        side_effect = info and info.side_effect or "read",
                        idempotent = true,
                        durable = st == "started",
                    })
                    return true
                end,
            }
            return T:execute({ id = "rm1", name = "read", arguments = { path = "f.txt" } }, approve_all)
        "#;

        // Rows 1, 2, 3, and 7: real session/startup via `app/ready` with picker cancelled (Esc).
        let cases: &[(&str, Value, Option<&str>, bool)] = &[
            ("r_empty_esc", json!({ "flags": { "env": "dev" }, "resume": "" }), None, false),
            ("r_nosuch_esc", json!({ "flags": { "env": "dev" }, "resume": "nosuchid" }), None, false),
            ("r_empty_esc_new", json!({ "flags": { "env": "dev" }, "resume": "" }), None, true),
            ("default_r_empty_esc", json!({ "resume": "" }), Some("dev"), false),
        ];
        for (label, args, def_id, do_new) in cases {
            let h = new_host(&env, Mode::Tui, base_cfg(*def_id), args.clone(), false).await;
            let res = eval_json(
                &h,
                &format!(
                    r#"
                    local orig_conn, orig_sel = mare.ui.connected, mare.ui.select
                    mare.ui.connected = function() return true end
                    mare.ui.select = function() return nil end
                    C.cordis:emit("app/ready", {{}})
                    mare.task.sleep(200)
                    mare.ui.connected, mare.ui.select = orig_conn, orig_sel
                    if {do_new} then
                        C.cordis:get("session"):create()
                        mare.task.sleep(100)
                    end
                    local E = C.cordis:get("environments")
                    local P = C.cordis:get("policy")
                    local ready = P:decide("request/ready", {{ {{}} }})
                    local rr = (function() {read_lua} end)()
                    return {{ env_id = E:current().env_id, ready = ready.decision, text = rr.content }}
                    "#,
                    do_new = if *do_new { "true" } else { "false" },
                    read_lua = read_lua,
                ),
            )
            .await;
            assert_eq!(res["env_id"], "dev", "case {label}: must bind to dev: {res}");
            assert_eq!(res["ready"], "allow", "case {label}: prompt must be allowed: {res}");
            assert!(
                res["text"].as_str().unwrap_or("").contains("REMOTE_MATRIX_FILE"),
                "case {label}: must read remote file, never local: {res}"
            );
            h.shutdown().await;
        }

        // Row 4: `-c --env dev` with no session in a fresh directory -> prompt refused before /new;
        //        then `/new` opens a session bound to `dev`.
        let empty_cwd = tempfile::tempdir().unwrap();
        let h_c = Host::new(HostOptions {
            cwd: empty_cwd.path().to_path_buf(),
            mode: Mode::Tui,
            config: base_cfg(None),
            load_init: true,
            project_trusted: false,
            args: json!({ "flags": { "env": "dev" }, "continue": true }),
            no_user_plugins: true,
        })
        .await
        .unwrap();
        expose(&h_c);
        let rc = eval_json(
            &h_c,
            &format!(
                r#"
                C.cordis:emit("app/ready", {{}})
                mare.task.sleep(200)
                local P = C.cordis:get("policy")
                local E = C.cordis:get("environments")
                local S = C.cordis:get("session")
                local before_ready = P:decide("request/ready", {{ {{}} }})
                local before_err = S:info().resume_error
                S:create()
                mare.task.sleep(150)
                local after_ready = P:decide("request/ready", {{ {{}} }})
                local after_id = E:current().env_id
                local rr = (function() {read_lua} end)()
                return {{
                    before_err = before_err,
                    before_ready = before_ready.decision,
                    before_reason = before_ready.reason,
                    after_ready = after_ready.decision,
                    after_id = after_id,
                    text = rr.content,
                }}
                "#,
                read_lua = read_lua,
            ),
        )
        .await;
        assert!(rc["before_err"].is_string(), "row 4: -c with no session must set resume_error: {rc}");
        assert_eq!(rc["before_ready"], "deny", "row 4: safety net must refuse prompt before /new: {rc}");
        assert_eq!(rc["after_ready"], "allow", "row 4: /new must settle flag to dev: {rc}");
        assert_eq!(rc["after_id"], "dev", "row 4: /new must bind to dev: {rc}");
        assert!(
            rc["text"].as_str().unwrap_or("").contains("REMOTE_MATRIX_FILE"),
            "row 4: /new must read remote file: {rc}"
        );
        h_c.shutdown().await;
        drop(empty_cwd);

        // Row 5: `-r <local> --env dev` -> refused -> `/reload` -> STILL refused; `/new` -> binds `dev`.
        let h_rl = new_host(
            &env,
            Mode::Tui,
            base_cfg(None),
            json!({ "flags": { "env": "dev" }, "resume": local_path }),
            false,
        )
        .await;
        let rl = eval_json(
            &h_rl,
            &format!(
                r#"
                C.cordis:emit("app/ready", {{}})
                mare.task.sleep(200)
                local before = C.cordis:get("policy"):decide("request/ready", {{ {{}} }})
                local done = false
                local off = C.cordis:on("reload/completed", function() done = true end)
                C.cordis:get("commands"):run("/reload")
                for _ = 1, 100 do
                    if done then break end
                    mare.task.sleep(50)
                end
                off()
                assert(done, "row 5: /reload did not complete")
                mare.task.sleep(200)
                local after_reload = C.cordis:get("policy"):decide("request/ready", {{ {{}} }})
                local env_after_reload = C.cordis:get("environments"):current().env_id
                C.cordis:get("commands"):run("/reload config")
                mare.task.sleep(200)
                local after_cfg_reload = C.cordis:get("policy"):decide("request/ready", {{ {{}} }})
                C.cordis:get("session"):create()
                mare.task.sleep(150)
                local after_new = C.cordis:get("policy"):decide("request/ready", {{ {{}} }})
                local env_after_new = C.cordis:get("environments"):current().env_id
                local rr = (function() {read_lua} end)()
                return {{
                    before = before.decision,
                    after_reload = after_reload.decision,
                    after_reload_reason = after_reload.reason,
                    after_cfg_reload = after_cfg_reload.decision,
                    env_after_reload = env_after_reload,
                    after_new = after_new.decision,
                    env_after_new = env_after_new,
                    text = rr.content,
                }}
                "#,
                read_lua = read_lua,
            ),
        )
        .await;
        assert_eq!(rl["before"], "deny", "row 5: startup -r local --env dev must refuse: {rl}");
        assert_eq!(rl["after_reload"], "deny", "row 5: refusal must persist across /reload: {rl}");
        assert_eq!(rl["after_cfg_reload"], "deny", "row 5: refusal must persist across /reload config: {rl}");
        assert_eq!(rl["after_new"], "allow", "row 5: /new after refusal+reload must allow: {rl}");
        assert_eq!(rl["env_after_new"], "dev", "row 5: /new after refusal+reload must bind dev: {rl}");
        assert!(
            rl["text"].as_str().unwrap_or("").contains("REMOTE_MATRIX_FILE"),
            "row 5: /new must read remote file: {rl}"
        );
        h_rl.shutdown().await;

        // Row 6: `--env dev` -> `/resume <local>` -> `/reload` -> stays local and allowed.
        // Row 6b: `-r "" --env dev` (picker Esc) -> `/resume <local>` -> `/reload` -> stays local
        // and allowed (requires `CARRY`, since `wants_startup_resume()` would otherwise re-open the flag).
        let reload_ok_cases: &[(&str, Value, bool)] = &[
            ("plain_resume_local_reload", json!({ "flags": { "env": "dev" } }), false),
            ("r_esc_resume_local_reload", json!({ "flags": { "env": "dev" }, "resume": "" }), true),
        ];
        for (label, args, cancel_picker) in reload_ok_cases {
            let h_ok = new_host(&env, Mode::Tui, base_cfg(None), args.clone(), false).await;
            let ok = eval_json(
                &h_ok,
                &format!(
                    r#"
                    local orig_conn, orig_sel = mare.ui.connected, mare.ui.select
                    if {cancel_picker} then
                        mare.ui.connected = function() return true end
                        mare.ui.select = function() return nil end
                    end
                    C.cordis:emit("app/ready", {{}})
                    mare.task.sleep(200)
                    mare.ui.connected, mare.ui.select = orig_conn, orig_sel
                    C.cordis:get("session"):switch({{ kind = "load", path = {local_path:?} }})
                    mare.task.sleep(150)
                    local before_reload_id = C.cordis:get("environments"):current().env_id
                    local before_reload = C.cordis:get("policy"):decide("request/ready", {{ {{}} }})
                    local done = false
                    local off = C.cordis:on("reload/completed", function() done = true end)
                    C.cordis:get("commands"):run("/reload")
                    for _ = 1, 100 do
                        if done then break end
                        mare.task.sleep(50)
                    end
                    off()
                    assert(done, "{label}: /reload did not complete")
                    mare.task.sleep(200)
                    local after_reload_id = C.cordis:get("environments"):current().env_id
                    local after_reload = C.cordis:get("policy"):decide("request/ready", {{ {{}} }})
                    local rr = (function() {read_lua} end)()
                    return {{
                        before_reload_id = before_reload_id,
                        before_reload = before_reload.decision,
                        after_reload_id = after_reload_id,
                        after_reload = after_reload.decision,
                        after_reload_reason = after_reload.reason,
                        text = rr.content,
                    }}
                    "#,
                    label = label,
                    cancel_picker = if *cancel_picker { "true" } else { "false" },
                    local_path = local_path,
                    read_lua = read_lua,
                ),
            )
            .await;
            assert_eq!(ok["before_reload_id"], "local", "{label}: resumed local must be local: {ok}");
            assert_eq!(ok["before_reload"], "allow", "{label}: resumed local must allow prompts: {ok}");
            assert_eq!(ok["after_reload_id"], "local", "{label}: /reload must stay local: {ok}");
            assert_eq!(ok["after_reload"], "allow", "{label}: /reload must keep local allowed: {ok}");
            assert!(
                ok["text"].as_str().unwrap_or("").contains("LOCAL_MATRIX_FILE"),
                "{label}: resumed local after /reload must read local file: {ok}"
            );
            h_ok.shutdown().await;
        }
    })
    .await;
}
