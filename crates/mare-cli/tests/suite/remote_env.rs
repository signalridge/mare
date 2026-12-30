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

            local write_res = T:execute({ id = "w1", name = "write", arguments = { path = "local-only.txt", content = "PWNED" } }, { approve = trap_approve })
            local bash_res = T:execute({ id = "b1", name = "bash", arguments = { command = "echo local" } }, { approve = trap_approve })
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
                bash_res = bash_res,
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
        assert_eq!(names.get("independent_tool"), Some(&json!(true)));
        for hidden in [
            "write",
            "edit",
            "apply_patch",
            "bash",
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

        for (label, r) in [
            ("write", &res["write_res"]),
            ("bash", &res["bash_res"]),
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
        assert!(prompt.contains("ls, read"), "prompt must list target-aware tools: {prompt}");
        assert!(prompt.contains("!cmd is disabled"), "prompt must honestly state !cmd is disabled: {prompt}");
        assert!(prompt.contains("@path"), "prompt must honestly state @path is local today: {prompt}");
        assert!(
            prompt.contains("instructions and skills"),
            "prompt must honestly state instructions/skills are local today: {prompt}"
        );
        assert_eq!(r2["saw_env"], "dev-box", "approval info must carry environment = dev-box");
        assert_eq!(r2["saw_unconfined"], true, "remote read must be unconfined until P3");
        assert!(r2["read_content"].as_str().unwrap().contains("hello"), "unexpected read result: {r2}");

        let env_out = r2["env_out"].as_str().unwrap();
        assert!(env_out.contains("dev-box"), "/env output missing dev-box: {env_out}");
        assert!(env_out.contains("Still local today"), "/env must state what is local today: {env_out}");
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

        // 3. `!cmd` in a bound session is refused with a warning without running locally.
        let marker = env2.cwd.join("bang-ran-locally");
        let cmd_text = format!("!touch {}", marker.display());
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
                mare.task.sleep(500)
                mare.ui.connected, mare.ui.notify = orig_conn, orig_notify
                return {{ handled = ev.handled == true, notes = notes }}
                "#
            ),
        )
        .await;
        assert_eq!(bang_res["handled"], true, "!cmd submit must be handled (refused) in bound session");
        let notes = bang_res["notes"].to_string();
        assert!(
            notes.contains("!cmd is disabled while bound to remote environment dev-box"),
            "expected !cmd refusal notice, got: {notes}"
        );
        assert!(!marker.exists(), "!cmd must NOT run locally while bound to remote env");

        h2.shutdown().await;
    })
    .await;
}
