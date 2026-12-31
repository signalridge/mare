//! Integration tests for P2c local surfaces in remote-bound sessions:
//! - `@path` resolves on the target (file, folder, line range, missing, local-only, image,
//!   oversize, offline/slow with bounded wait and prompt preserved, pasted images unaffected,
//!   `<env>:<path>` labelling)
//! - `@` completion is off while bound remote (one-time notice) and back after `/env local`
//! - Local project AGENTS.md / CLAUDE.md and subdirectory appends are dropped (user-global kept),
//!   and local skills are dropped from system prompt, `$name`, `/skills`, and `/skill:*`;
//!   switching with `/env` updates both on the next request
//! - `/add-dir` and `--add-dir` are refused (including together with `--env` and when binding
//!   later with extra dirs)
//! - Session picker label `dev-box:/cwd` for bound sessions; unbound sessions unchanged
#![cfg(unix)]

use std::sync::Arc;
use std::time::Instant;

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;
use serde_json::{Value, json};

use crate::common::*;

fn exec_server_cmd() -> Value {
    let bin = mare_bin();
    json!(["sh", "-c", "exec \"$@\"", "launcher", bin, "exec-server", "--stdio"])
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

#[tokio::test]
async fn remote_at_path_file_dir_range_image_oversize_and_no_local_fallback() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let sub_remote = remote_dir.path().join("rdir");
        std::fs::create_dir_all(&sub_remote).unwrap();

        std::fs::write(env.cwd.join("shared.txt"), "LOCAL_SECRET_DO_NOT_ATTACH\n").unwrap();
        std::fs::write(env.cwd.join("only-local.txt"), "ONLY_ON_LOCAL_MACHINE\n").unwrap();

        std::fs::write(remote_dir.path().join("shared.txt"), "REMOTE_VALUE_42\n").unwrap();
        std::fs::write(remote_dir.path().join("only-remote.txt"), "FROM_TARGET_ONLY\n").unwrap();
        std::fs::write(remote_dir.path().join("notes.txt"), "alpha\nbeta\ngamma\ndelta\n").unwrap();
        std::fs::write(sub_remote.join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(sub_remote.join("b.txt"), "hi\n").unwrap();
        std::fs::write(remote_dir.path().join("big.txt"), "x".repeat(2048)).unwrap();
        // Minimal PNG signature + zero bytes so sniff detects binary image.
        std::fs::write(remote_dir.path().join("pic.png"), b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "file-ref": { "max_bytes": 512, "max_total_bytes": 4096 },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(), "cwd": remote_dir.path() }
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
            local function run(text, extra_blocks)
                local content = { { type = "text", text = text } }
                for _, b in ipairs(extra_blocks or {}) do content[#content + 1] = b end
                local msg = { role = "user", content = content }
                local out = C.cordis:get("bus"):waterfall("input/transform", msg) or msg
                return out
            end
            local pasted = { { type = "image", data = "AAAA", mime = "image/png" } }
            return {
                shared = run("check @shared.txt and @only-remote.txt", pasted),
                local_only = run("check @only-local.txt and @missing-on-target.txt"),
                dir = run("list @rdir"),
                range = run("see @notes.txt:2-3 and @notes.txt:99-100"),
                single_line = run("see @notes.txt:4"),
                img_big = run("see @pic.png and @big.txt"),
                host_port = run("connect to @host:22 later"),
            }
            "#,
        )
        .await;

        let text_of = |v: &Value| -> String {
            v["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|b| b["type"] == "text")
                .map(|b| b["text"].as_str().unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n")
        };

        // Target wins over local, remote-only attaches, and pasted image stays intact.
        let shared = text_of(&res["shared"]);
        assert!(shared.contains("REMOTE_VALUE_42"), "must attach remote content: {shared}");
        assert!(shared.contains("FROM_TARGET_ONLY"), "must attach remote-only content: {shared}");
        assert!(!shared.contains("LOCAL_SECRET_DO_NOT_ATTACH"), "must never attach local content: {shared}");
        assert!(shared.contains(r#"path="dev-box:shared.txt""#), "block must label target env: {shared}");
        assert!(shared.contains(r#"path="dev-box:only-remote.txt""#), "block must label target env: {shared}");
        assert!(
            res["shared"]["content"].as_array().unwrap().iter().any(|b| b["type"] == "image" && b["data"] == "AAAA"),
            "pasted image must be unaffected: {}",
            res["shared"]
        );

        // Local-only and missing paths fail honestly and never leak local content.
        let local_only = text_of(&res["local_only"]);
        assert!(!local_only.contains("ONLY_ON_LOCAL_MACHINE"), "must never attach local-only file: {local_only}");
        assert!(
            local_only.contains("[@dev-box:only-local.txt not attached: no such file or directory on dev-box"),
            "must report local-only path missing on target: {local_only}"
        );
        assert!(
            local_only.contains("[@dev-box:missing-on-target.txt not attached: no such file or directory on dev-box"),
            "must report missing path on target: {local_only}"
        );

        // Folder listing from target.
        let dir = text_of(&res["dir"]);
        assert!(dir.contains(r#"<directory path="dev-box:rdir">"#), "directory block must label target: {dir}");
        assert!(dir.contains("a.rs") && dir.contains("b.txt"), "directory listing missing entries: {dir}");

        // Line range and past-EOF line range.
        let range = text_of(&res["range"]);
        assert!(range.contains(r#"lines="2-3""#) && range.contains(r#"path="dev-box:notes.txt""#), "{range}");
        assert!(range.contains("2\tbeta") && range.contains("3\tgamma"), "{range}");
        assert!(!range.contains("1\talpha") && !range.contains("4\tdelta"), "{range}");
        assert!(range.contains("past end of file (4 lines)"), "past-EOF range must explain why: {range}");

        let single = text_of(&res["single_line"]);
        assert!(single.contains(r#"lines="4""#) && single.contains("4\tdelta"), "{single}");

        // Image and oversized file get clear skip notes without duplicate read-tool tails.
        let img_big = text_of(&res["img_big"]);
        assert!(
            img_big.contains("[@dev-box:pic.png not attached: image file — use the read tool if it is needed]"),
            "image must be skipped with a single tail: {img_big}"
        );
        assert_eq!(
            img_big.matches("use the read tool").count(),
            2,
            "expected one read-tool hint for pic.png and one for big.txt: {img_big}"
        );
        assert!(
            img_big.contains("[@dev-box:big.txt not attached: 2048 bytes, over the 512-byte limit per file"),
            "oversized file must report size limit: {img_big}"
        );

        // Non-explicit range like @host:22 must stay silent when base doesn't exist on target.
        let host_port = text_of(&res["host_port"]);
        assert!(!host_port.contains("not attached"), "@host:22 must not emit a skip note: {host_port}");

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_at_path_offline_and_slow_target_bounded_wait_keeps_prompt() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("local.txt"), "MUST_NOT_FALLBACK_LOCAL\n").unwrap();

        let h_offline = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "environments": {
                        "default": "down-box",
                        "connect_timeout_ms": 2000,
                        "list": {
                            "down-box": { "command": ["sh", "-c", "exit 1"], "cwd": "/work" }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        let off = eval_json(
            &h_offline,
            r#"
            local msg = { role = "user", content = { { type = "text", text = "keep my prompt @local.txt" } } }
            return C.cordis:get("bus"):waterfall("input/transform", msg) or msg
            "#,
        )
        .await;
        let off_prompt = off["content"][0]["text"].as_str().unwrap();
        let off_note = off["content"][1]["text"].as_str().unwrap();
        assert_eq!(off_prompt, "keep my prompt @local.txt", "original prompt text must be kept");
        assert!(off_note.contains("@down-box:local.txt not attached"), "{off_note}");
        assert!(off_note.contains("could not reach down-box"), "{off_note}");
        assert!(!off_note.contains("MUST_NOT_FALLBACK_LOCAL"), "offline target must never read locally: {off_note}");
        assert!(!off_note.contains("Tell the user"), "must not leak model-only text: {off_note}");
        assert!(!off_note.contains("use the read tool"), "offline note must not suggest read tool: {off_note}");
        h_offline.shutdown().await;

        let h_slow = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "environments": {
                        "default": "slow-box",
                        "connect_timeout_ms": 250,
                        "list": {
                            "slow-box": { "command": ["sh", "-c", "sleep 10"], "cwd": "/work" }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        let t0 = Instant::now();
        let slow = eval_json(
            &h_slow,
            r#"
            local msg = { role = "user", content = { { type = "text", text = "slow prompt @local.txt" } } }
            return C.cordis:get("bus"):waterfall("input/transform", msg) or msg
            "#,
        )
        .await;
        let elapsed = t0.elapsed();
        assert!(elapsed.as_secs() < 5, "slow target wait must be bounded, took {elapsed:?}");
        assert_eq!(slow["content"][0]["text"], "slow prompt @local.txt", "prompt text must be kept on timeout");
        let slow_note = slow["content"][1]["text"].as_str().unwrap();
        assert!(slow_note.contains("@slow-box:local.txt not attached"), "{slow_note}");
        assert!(slow_note.contains("timed out") || slow_note.contains("could not reach slow-box"), "{slow_note}");
        assert!(!slow_note.contains("MUST_NOT_FALLBACK_LOCAL"), "{slow_note}");
        assert!(!slow_note.contains("use the read tool"), "timeout note must not suggest read tool: {slow_note}");
        h_slow.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_at_completion_source_enabled_notice_and_restore_on_local() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        std::fs::write(env.cwd.join("local_comp_item.rs"), "fn f() {}\n").unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(), "cwd": remote_dir.path() }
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
            local notices = {}
            local orig_conn, orig_notify = mare.ui.connected, mare.ui.notify
            mare.ui.connected = function() return true end
            mare.ui.notify = function(msg, lvl) notices[#notices + 1] = { msg = msg, lvl = lvl } end

            -- Inspect the registered `files` completion source directly by capturing it from a
            -- tiny test plugin that reloads file-ref isn't possible; instead drive `file-ref`
            -- completion via a fresh sub-plugin? No: wrap mare.ui.completion.register and check
            -- `file_ref:search()` across /env transitions!
            local E = C.cordis:get("environments")
            local FR = C.cordis:get("file_ref")
            local s_remote = FR:search("local_comp")
            assert(E:use("local"))
            local s_local = FR:search("local_comp")
            assert(E:use("dev-box"))
            local s_remote_again = FR:search("local_comp")

            mare.ui.connected, mare.ui.notify = orig_conn, orig_notify
            return {
                s_remote = s_remote.data,
                s_local = s_local.data,
                s_remote_again = s_remote_again.data,
            }
            "#,
        )
        .await;

        assert_eq!(res["s_remote"], json!([]), "remote search must be empty");
        assert!(
            res["s_local"].as_array().unwrap().iter().any(|x| x["path"] == "local_comp_item.rs"),
            "search must return local files after /env local: {}",
            res["s_local"]
        );
        assert_eq!(res["s_remote_again"], json!([]), "remote search must be empty again after rebinding");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_drops_local_project_instructions_and_skills_and_restores_on_local() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let sub_dir = env.cwd.join("sub");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::create_dir_all(env.config_dir().join("skills/user-skill")).unwrap();
        std::fs::create_dir_all(env.cwd.join(".mare/skills/proj-skill")).unwrap();

        std::fs::write(env.config_dir().join("AGENTS.md"), "USER_GLOBAL_KEEP_ME\n").unwrap();
        std::fs::write(env.cwd.join("AGENTS.md"), "LOCAL_PROJECT_DROP_ME\n").unwrap();
        std::fs::write(sub_dir.join("AGENTS.md"), "LOCAL_SUBDIR_DROP_ME\n").unwrap();
        std::fs::write(sub_dir.join("hello.txt"), "hello\n").unwrap();
        std::fs::write(
            env.config_dir().join("skills/user-skill/SKILL.md"),
            "---\nname: user-skill\ndescription: User skill desc\n---\nUSER_SKILL_BODY\n",
        )
        .unwrap();
        std::fs::write(
            env.cwd.join(".mare/skills/proj-skill/SKILL.md"),
            "---\nname: proj-skill\ndescription: Project skill desc\n---\nPROJ_SKILL_BODY\n",
        )
        .unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(), "cwd": remote_dir.path() }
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
            local context = C.cordis:get("context")
            local commands = C.cordis:get("commands")
            local E = C.cordis:get("environments")
            local llm = C.cordis:get("llm")
            local model = llm:current()

            local function snap()
                local sp = context:system_prompt(model)
                local msg = { role = "user", content = { { type = "text", text = "try $user-skill and $proj-skill" } } }
                local out = C.cordis:get("bus"):waterfall("input/transform", msg) or msg
                local has_user_cmd = commands:get("skill:user-skill") ~= nil
                local has_proj_cmd = commands:get("skill:proj-skill") ~= nil
                local skills = context:skills()
                local mention_text = ""
                for _, b in ipairs(out.content or {}) do
                    if b.type == "text" then mention_text = mention_text .. "\n" .. b.text end
                end
                local tool_after = C.cordis:get("bus"):waterfall("tool/after", {
                    call = { name = "read", arguments = { path = "sub/hello.txt" } },
                    result = { content = "file body" },
                })
                local ta_text = type(tool_after.result.content) == "string" and tool_after.result.content or ""
                return {
                    sp = sp,
                    skill_count = #skills,
                    has_user_cmd = has_user_cmd,
                    has_proj_cmd = has_proj_cmd,
                    mention_text = mention_text,
                    ta_text = ta_text,
                }
            end

            -- Wait briefly for the spawned `environments/bound` command sync after startup.
            for _ = 1, 50 do
                if commands:get("skill:user-skill") == nil and commands:get("skill:proj-skill") == nil then
                    break
                end
                mare.task.sleep(10)
            end
            local remote_before = snap()
            assert(E:use("local"))
            mare.task.sleep(100)
            local local_mid = snap()
            assert(E:use("dev-box"))
            mare.task.sleep(100)
            local remote_after = snap()
            return { remote_before = remote_before, local_mid = local_mid, remote_after = remote_after }
            "#,
        )
        .await;

        let rb = &res["remote_before"];
        let rb_sp = rb["sp"].as_str().unwrap();
        assert!(rb_sp.contains("USER_GLOBAL_KEEP_ME"), "user-global AGENTS.md must be kept: {rb_sp}");
        assert!(!rb_sp.contains("LOCAL_PROJECT_DROP_ME"), "local project AGENTS.md must be dropped: {rb_sp}");
        assert!(!rb_sp.contains("user-skill"), "local user skill must be dropped from prompt: {rb_sp}");
        assert!(!rb_sp.contains("proj-skill"), "local project skill must be dropped from prompt: {rb_sp}");
        assert_eq!(rb["skill_count"], 0, "context:skills() must be empty when bound remote");
        assert_eq!(rb["has_user_cmd"], false, "/skill:user-skill must be absent when bound remote");
        assert_eq!(rb["has_proj_cmd"], false, "/skill:proj-skill must be absent when bound remote");
        assert!(!rb["mention_text"].as_str().unwrap().contains("USER_SKILL_BODY"), "$name must not expand remotely");
        assert!(!rb["mention_text"].as_str().unwrap().contains("PROJ_SKILL_BODY"), "$name must not expand remotely");
        assert!(!rb["ta_text"].as_str().unwrap().contains("LOCAL_SUBDIR_DROP_ME"), "subdir AGENTS.md must be dropped");

        let lm = &res["local_mid"];
        let lm_sp = lm["sp"].as_str().unwrap();
        assert!(lm_sp.contains("USER_GLOBAL_KEEP_ME"), "user-global AGENTS.md kept locally");
        assert!(lm_sp.contains("LOCAL_PROJECT_DROP_ME"), "local project AGENTS.md restored on /env local");
        assert!(lm_sp.contains("user-skill") && lm_sp.contains("proj-skill"), "local skills restored on /env local");
        assert!(lm["skill_count"].as_u64().unwrap() >= 2, "context:skills() restored on /env local");
        assert_eq!(lm["has_user_cmd"], true, "/skill:user-skill restored on /env local");
        assert_eq!(lm["has_proj_cmd"], true, "/skill:proj-skill restored on /env local");
        assert!(lm["mention_text"].as_str().unwrap().contains("USER_SKILL_BODY"), "$name restored on /env local");
        assert!(lm["ta_text"].as_str().unwrap().contains("LOCAL_SUBDIR_DROP_ME"), "subdir AGENTS.md restored locally");

        let ra = &res["remote_after"];
        let ra_sp = ra["sp"].as_str().unwrap();
        assert!(!ra_sp.contains("LOCAL_PROJECT_DROP_ME"), "re-binding remote drops project AGENTS.md again");
        assert_eq!(ra["skill_count"], 0, "re-binding remote drops skills again");
        assert_eq!(ra["has_user_cmd"], false, "re-binding remote drops /skill:user-skill again");

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_refuses_add_dir_combined_flags_and_switch_with_extra_dirs() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let extra_dir = tempfile::tempdir().unwrap();

        // 1. Bound remote session refuses /add-dir (with arg and bare) and session:add_workspace_dirs.
        let h_bound = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "environments": {
                        "default": "dev-box",
                        "list": { "dev-box": { "command": exec_server_cmd(), "cwd": remote_dir.path() } }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        let r1 = eval_json(
            &h_bound,
            &format!(
                r#"
                local cmds = C.cordis:get("commands")
                local sess = C.cordis:get("session")
                local E = C.cordis:get("environments")
                local ok_cmd, err_cmd = pcall(cmds.run, cmds, "/add-dir {extra}")
                local ok_bare, err_bare = pcall(cmds.run, cmds, "/add-dir")
                local ok_svc, err_svc = pcall(sess.add_workspace_dirs, sess, {{ {extra:?} }})
                assert(E:use("local"))
                local ok_local = pcall(sess.add_workspace_dirs, sess, {{ {extra:?} }})
                return {{
                    ok_cmd = ok_cmd,
                    err_cmd = tostring(err_cmd),
                    ok_bare = ok_bare,
                    err_bare = tostring(err_bare),
                    ok_svc = ok_svc,
                    err_svc = tostring(err_svc),
                    ok_local = ok_local,
                }}
                "#,
                extra = extra_dir.path().display()
            ),
        )
        .await;
        assert_eq!(r1["ok_cmd"], false);
        assert!(r1["err_cmd"].as_str().unwrap().contains("extra directories are local; not available on dev-box"));
        assert_eq!(r1["ok_bare"], false);
        assert!(r1["err_bare"].as_str().unwrap().contains("extra directories are local; not available on dev-box"));
        assert_eq!(r1["ok_svc"], false);
        assert!(r1["err_svc"].as_str().unwrap().contains("extra directories are local; not available on dev-box"));
        assert_eq!(r1["ok_local"], true, "after /env local, add_workspace_dirs must work again");
        h_bound.shutdown().await;

        // 2. Starting with --add-dir and --env together fails startup with the design sentence.
        let h_both = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "environments": {
                        "list": { "dev-box": { "command": exec_server_cmd(), "cwd": remote_dir.path() } }
                    }
                }
            }),
            json!({
                "no_session": true,
                "add_dirs": [extra_dir.path()],
                "flags": { "env": "dev-box" }
            }),
            true,
        )
        .await;
        let r2 = eval_json(&h_both, "return C.cordis:get('session'):info()").await;
        assert!(
            r2["resume_error"].as_str().unwrap_or("").contains("extra directories are local; not available on dev-box"),
            "combined --add-dir and --env must fail startup: {r2}"
        );
        h_both.shutdown().await;

        // 3. A session that already has extra local directories refuses /env use dev-box.
        let h_extra = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "environments": {
                        "list": { "dev-box": { "command": exec_server_cmd(), "cwd": remote_dir.path() } }
                    }
                }
            }),
            json!({ "no_session": true, "add_dirs": [extra_dir.path()] }),
            true,
        )
        .await;
        let r3 = eval_json(
            &h_extra,
            r#"
            local E = C.cordis:get("environments")
            local ok, res_or_err = pcall(E.use, E, "dev-box")
            return { ok = ok == true and res_or_err == true, err = tostring(res_or_err) }
            "#,
        )
        .await;
        assert_eq!(r3["ok"], false);
        assert!(
            r3["err"].as_str().unwrap().contains("extra directories are local; not available on dev-box"),
            "binding later with extra dirs must refuse: {r3}"
        );
        h_extra.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_session_picker_label_and_unbound_unchanged() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "environments": {
                        "list": { "dev-box": { "command": exec_server_cmd(), "cwd": remote_dir.path() } }
                    }
                }
            }),
            json!({}),
            true,
        )
        .await;

        let remote_str = remote_dir.path().to_string_lossy().to_string();
        let res = eval_json(
            &h,
            &format!(
                r#"
                local pr = require("session.picker_rows")({{
                    msg_text = function() return "" end,
                    own_prompt = function() return true end,
                }})
                local bound_row = {{
                    session_id = "bound-11111111",
                    cwd = "/local/launch",
                    env_id = "dev-box",
                    env_cwd = {remote_str:?},
                    updated_at_ms = mare.task.now(),
                    messages = 3,
                    title = "Remote work",
                }}
                local local_row = {{
                    session_id = "local-22222222",
                    cwd = "/local/launch",
                    updated_at_ms = mare.task.now(),
                    messages = 2,
                    title = "Local work",
                }}
                local rows = pr.picker_rows({{ bound_row, local_row }}, {{ sort = "updated", named = false }})
                local look = {{
                    rows = pr.look("comfortable", {{}}),
                    width = 80,
                    base = "/local/launch",
                    short = {{ ["bound-11111111"] = "bound-11", ["local-22222222"] = "local-22" }},
                    marks = {{}},
                }}
                local items_proj = pr.picker_items(rows, false, 20, false, 0, look)
                local items_all = pr.picker_items(rows, true, 20, false, 0, look)
                local prev_bound = mare.json.encode(pr.session_preview(bound_row, false, "bound-11"))
                local prev_local = mare.json.encode(pr.session_preview(local_row, false, "local-22"))
                local b_lines_proj = mare.json.encode(items_proj[2].lines)
                local l_lines_proj = mare.json.encode(items_proj[3].lines)
                local b_lines_all = mare.json.encode(items_all[2].lines)
                return {{
                    b_detail_proj = items_proj[2].detail,
                    l_detail_proj = items_proj[3].detail,
                    b_lines_proj = b_lines_proj,
                    l_lines_proj = l_lines_proj,
                    b_lines_all = b_lines_all,
                    prev_bound = prev_bound,
                    prev_local = prev_local,
                }}
                "#,
                remote_str = remote_str,
            ),
        )
        .await;

        let expected_label = format!("dev-box:{remote_str}");
        assert!(res["b_detail_proj"].as_str().unwrap().contains(&expected_label), "{}", res["b_detail_proj"]);
        assert!(!res["l_detail_proj"].as_str().unwrap().contains("dev-box"), "{}", res["l_detail_proj"]);
        assert!(res["b_lines_proj"].as_str().unwrap().contains("dev-box:"), "{}", res["b_lines_proj"]);
        assert!(
            res["b_lines_proj"]
                .as_str()
                .unwrap()
                .contains(remote_dir.path().file_name().unwrap().to_string_lossy().as_ref()),
            "{}",
            res["b_lines_proj"]
        );
        assert!(!res["l_lines_proj"].as_str().unwrap().contains("/local/launch"), "unbound same-cwd row stays clean");
        assert!(res["b_lines_all"].as_str().unwrap().contains("dev-box:"), "{}", res["b_lines_all"]);
        assert!(res["prev_bound"].as_str().unwrap().contains(&expected_label), "{}", res["prev_bound"]);
        assert!(!res["prev_local"].as_str().unwrap().contains("env"), "{}", res["prev_local"]);

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_at_completion_tui_enabled_notifies_once_and_restores_on_local() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        std::fs::write(env.cwd.join("tui_comp_file.txt"), "hello\n").unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "environments": {
                        "default": "dev-box",
                        "list": { "dev-box": { "command": exec_server_cmd(), "cwd": remote_dir.path() } }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        // Drive the real `files` completion source registered by `file-ref` through the TUI host.
        let src = include_str!("../../../mare-plugin/preset/plugins/file-ref.lua");
        let r = eval_json(
            &h,
            &format!(
                r#"
            local E = C.cordis:get("environments")
            local notices = {{}}
            local orig_conn, orig_notify = mare.ui.connected, mare.ui.notify
            mare.ui.connected = function() return true end
            mare.ui.notify = function(msg, lvl) notices[#notices + 1] = msg end

            -- Trigger completion enabled() twice while remote, switch local, verify enabled,
            -- switch back to remote, verify notice fires once again.
            local mod = assert(load({src:?}, "@file-ref.lua"))()
            local reg_spec = nil
            local listeners = {{}}
            local fake_ctx = {{
                on = function(_, ev, fn) listeners[ev] = listeners[ev] or {{}}; listeners[ev][#listeners[ev] + 1] = fn end,
                effect = function() return function() end end,
                get = function(_, name)
                    if name == "environments" then return E end
                    return nil
                end,
                plugin = function() end,
                inject = function(_, deps, fn)
                    if deps[1] == "ui" then
                        fn({{ ui = {{ completion_register = function(_, spec) reg_spec = spec end }} }})
                    end
                end,
            }}
            mod.apply(fake_ctx, {{ max_bytes = 1024, max_total_bytes = 4096, limit = 10, refresh_ms = 1000 }})
            local e1 = reg_spec.enabled({{ token = "@" }})
            local e2 = reg_spec.enabled({{ token = "@foo" }})
            local n_after_two = #notices
            assert(E:use("local"))
            for _, fn in ipairs(listeners["environments/bound"] or {{}}) do fn({{ env_id = "local" }}) end
            local e_local = reg_spec.enabled({{ token = "@" }})
            assert(E:use("dev-box"))
            for _, fn in ipairs(listeners["environments/bound"] or {{}}) do fn({{ env_id = "dev-box" }}) end
            local e_remote_again = reg_spec.enabled({{ token = "@" }})
            local n_after_rebind = #notices

            mare.ui.connected, mare.ui.notify = orig_conn, orig_notify
            return {{
                e1 = e1,
                e2 = e2,
                n_after_two = n_after_two,
                notice = notices[1] or "",
                e_local = e_local,
                e_remote_again = e_remote_again,
                n_after_rebind = n_after_rebind,
            }}
            "#,
                src = src,
            ),
        )
        .await;
        assert_eq!(r["e1"], false);
        assert_eq!(r["e2"], false);
        assert_eq!(r["n_after_two"], 1, "completion-off notice must fire only once per binding: {r}");
        assert!(r["notice"].as_str().unwrap().contains("@ completion is off on dev-box"), "{r}");
        assert_eq!(r["e_local"], true, "completion must be back after /env local");
        assert_eq!(r["e_remote_again"], false);
        assert_eq!(r["n_after_rebind"], 2, "notice must fire once again after rebinding remote: {r}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_at_path_enforces_rules_env_symlinks_and_sensitive_without_dialog() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        std::fs::write(remote_dir.path().join("secret.key"), "REMOTE_KEY_SECRET\n").unwrap();
        std::fs::write(remote_dir.path().join("a.txt"), "REMOTE_A_FORBIDDEN\n").unwrap();
        std::fs::write(remote_dir.path().join("b.txt"), "REMOTE_B_ALLOWED\n").unwrap();
        std::fs::write(remote_dir.path().join("p.txt"), "REMOTE_P_PROMPT\n").unwrap();
        std::fs::write(remote_dir.path().join("ok.txt"), "REMOTE_OK_VALUE\n").unwrap();
        std::fs::write(remote_dir.path().join(".env"), "REMOTE_ENV_SECRET=1\n").unwrap();
        std::os::unix::fs::symlink(remote_dir.path().join("secret.key"), remote_dir.path().join("link.txt")).unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "auto",
                        "rules": [
                            { "tool": "read", "path": "**/*.key", "decision": "forbidden" },
                            { "path": "**/a.txt", "decision": "forbidden", "env": "dev-box" },
                            { "path": "**/b.txt", "decision": "forbidden", "env": "other-box" },
                            { "path": "**/p.txt", "decision": "prompt" }
                        ]
                    },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(), "cwd": remote_dir.path() }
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
            local dialogs = 0
            local orig_select = mare.ui.select
            mare.ui.select = function() dialogs = dialogs + 1; return 1 end
            local msg = {
                role = "user",
                content = { { type = "text", text = "check @secret.key @secret.key:1-1 @a.txt @b.txt @p.txt @link.txt @.env @ok.txt" } },
            }
            local out = C.cordis:get("bus"):waterfall("input/transform", msg) or msg
            mare.ui.select = orig_select
            local txt = ""
            for _, b in ipairs(out.content or {}) do
                if b.type == "text" then txt = txt .. "\n" .. b.text end
            end
            return { text = txt, dialogs = dialogs }
            "#,
        )
        .await;

        let txt = res["text"].as_str().unwrap();
        assert_eq!(res["dialogs"], 0, "typed remote @path must never open an approval dialog");
        assert!(!txt.contains("REMOTE_KEY_SECRET"), "pattern forbidden rule must block secret.key/link.txt: {txt}");
        assert!(!txt.contains("REMOTE_A_FORBIDDEN"), "env-scoped forbidden rule must block a.txt: {txt}");
        assert!(!txt.contains("REMOTE_P_PROMPT"), "prompt rule must block p.txt: {txt}");
        assert!(!txt.contains("REMOTE_ENV_SECRET"), "sensitive .env reminder must block .env: {txt}");
        assert!(txt.contains("REMOTE_B_ALLOWED"), "other-env forbidden rule must not block b.txt: {txt}");
        assert!(txt.contains("REMOTE_OK_VALUE"), "unmatched ok.txt must attach: {txt}");
        assert!(txt.contains("[@dev-box:secret.key not attached: forbidden by a permission rule"), "{txt}");
        assert!(txt.contains("[@dev-box:secret.key:1-1 not attached: forbidden by a permission rule"), "{txt}");
        assert!(txt.contains("[@dev-box:a.txt not attached: forbidden by a permission rule"), "{txt}");
        assert!(txt.contains("[@dev-box:link.txt not attached: forbidden by a permission rule"), "{txt}");
        assert!(txt.contains("[@dev-box:p.txt not attached:"), "{txt}");
        assert!(txt.contains("[@dev-box:.env not attached: credential path reminder"), "{txt}");

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn local_at_path_rule_declares_access_and_refuses_only_matching_paths() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join("adir")).unwrap();
        std::fs::write(env.cwd.join("adir/item.txt"), "x\n").unwrap();
        std::fs::write(env.cwd.join("secret.key"), "LOCAL_KEY_SECRET\n").unwrap();
        std::fs::write(env.cwd.join("ask.txt"), "LOCAL_ASK_SECRET\n").unwrap();
        std::fs::write(env.cwd.join("a.txt"), "LOCAL_A_OK\n").unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "auto",
                        "rules": [
                            { "path": "**/*.key", "decision": "forbidden" },
                            { "path": "**/ask.txt", "decision": "prompt" }
                        ]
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
            local dialogs = 0
            local orig_select = mare.ui.select
            mare.ui.select = function() dialogs = dialogs + 1; return 1 end
            local msg = { role = "user", content = { { type = "text", text = "check @secret.key @ask.txt @a.txt @adir" } } }
            local out = C.cordis:get("bus"):waterfall("input/transform", msg) or msg
            mare.ui.select = orig_select
            local txt = ""
            for _, b in ipairs(out.content or {}) do
                if b.type == "text" then txt = txt .. "\n" .. b.text end
            end
            return { text = txt, dialogs = dialogs }
            "#,
        )
        .await;

        let txt = res["text"].as_str().unwrap();
        assert_eq!(res["dialogs"], 0, "typed local @path must never open an approval dialog");
        assert!(!txt.contains("tool access declaration is required"), "must declare access: {txt}");
        assert!(!txt.contains("LOCAL_KEY_SECRET"), "forbidden *.key must be refused: {txt}");
        assert!(!txt.contains("LOCAL_ASK_SECRET"), "prompt ask.txt must be refused: {txt}");
        assert!(txt.contains("LOCAL_A_OK"), "unmatched a.txt must still attach: {txt}");
        assert!(txt.contains(r#"<directory path="adir">"#) && txt.contains("item.txt"), "dir must still attach: {txt}");

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_home_rules_read_symlinks_bash_and_sensitive_use_target_home() {
    local(async {
        let env = TestEnv::new().await;
        let remote_home = tempfile::tempdir().unwrap();
        let remote_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(remote_home.path().join(".ssh")).unwrap();
        std::fs::create_dir_all(remote_home.path().join(".config/mare")).unwrap();
        std::fs::write(remote_home.path().join(".ssh/id_test"), "REMOTE_SSH_KEY_SECRET\n").unwrap();
        std::fs::write(remote_home.path().join(".config/mare/auth.json"), "{\"token\":\"REMOTE_MARE_AUTH\"}\n")
            .unwrap();
        std::fs::write(remote_home.path().join("safe.txt"), "REMOTE_HOME_SAFE\n").unwrap();
        std::fs::write(remote_dir.path().join("ok.txt"), "REMOTE_DIR_OK\n").unwrap();
        std::os::unix::fs::symlink(remote_home.path().join(".ssh/id_test"), remote_dir.path().join("link_to_ssh"))
            .unwrap();
        std::os::unix::fs::symlink(
            remote_home.path().join(".config/mare/auth.json"),
            remote_dir.path().join("link_to_auth"),
        )
        .unwrap();

        let bin = mare_bin();
        let launcher = json!([
            "sh",
            "-c",
            "HOME=\"$1\" exec \"$2\" exec-server --stdio",
            "launcher",
            remote_home.path(),
            bin
        ]);
        let abs_ssh = remote_home.path().join(".ssh/id_test");
        let local_ssh = env.home.path().join(".ssh/id_local");
        let rh = remote_home.path().to_string_lossy().into_owned();
        let lh = env.home.path().to_string_lossy().into_owned();
        let rd = remote_dir.path().to_string_lossy().into_owned();

        // Case A: `~/.ssh/**` forbidden rule with full-access (`--yolo`) for `read`, plus `allow`
        // rule without `env`, unknown-home fail-closed, and local-home non-match.
        let h_rule = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "full-access",
                        "rules": [
                            { "path": "~/.ssh/**", "decision": "forbidden" },
                            { "path": "~/safe.txt", "decision": "allow" }
                        ]
                    },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": launcher.clone(), "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;

        let res_rule = eval_json(
            &h_rule,
            &format!(
                r#"
                local E = C.cordis:get("environments")
                local T = C.cordis:get("tools")
                local P = C.cordis:get("policy")
                assert(E:resolve())
                local msg = {{
                    role = "user",
                    content = {{ {{ type = "text", text = "check @~/.ssh/id_test @{abs_ssh} @link_to_ssh @~/safe.txt @ok.txt" }} }},
                }}
                local out = C.cordis:get("bus"):waterfall("input/transform", msg) or msg
                local at_text = ""
                for _, b in ipairs(out.content or {{}}) do
                    if b.type == "text" then at_text = at_text .. "\n" .. b.text end
                end
                local r_tilde = T:execute({{ id = "r1", name = "read", arguments = {{ path = "~/.ssh/id_test" }} }})
                local r_abs = T:execute({{ id = "r2", name = "read", arguments = {{ path = {abs_ssh_q:?} }} }})
                local r_link = T:execute({{ id = "r3", name = "read", arguments = {{ path = "link_to_ssh" }} }})
                local r_safe = T:execute({{ id = "r4", name = "read", arguments = {{ path = "~/safe.txt" }} }})
                -- Unknown remote home must fail closed (never allow).
                local v_unknown = P:decide("tool/before", {{
                    {{ id = "u1", name = "read", arguments = {{ path = "~/.ssh/id_test" }}, cwd = {rd:?} }},
                    {{
                        side_effect = "read",
                        read_only = true,
                        unconfined = false,
                        environment = "dev-box",
                        access_state = "declared",
                        access = {{ {{ kind = "file", op = "read", path = "~/.ssh/id_test", logical = "~/.ssh/id_test", target = "dev-box", recursive = false }} }},
                    }},
                }})
                -- Local home path must NOT match `~/.ssh/**` on a remote call with a different home.
                local v_local_home = P:decide("tool/before", {{
                    {{ id = "l1", name = "read", arguments = {{ path = {local_ssh_q:?} }}, cwd = {rd:?} }},
                    {{
                        side_effect = "read",
                        read_only = true,
                        unconfined = false,
                        environment = "dev-box",
                        environment_home = {rh:?},
                        access_state = "declared",
                        access = {{ {{ kind = "file", op = "read", path = {local_ssh_q:?}, logical = {local_ssh_q:?}, physical = {local_ssh_q:?}, target = "dev-box", recursive = false }} }},
                    }},
                }})
                return {{
                    at_text = at_text,
                    r_tilde_err = r_tilde.is_error == true,
                    r_tilde_content = tostring(r_tilde.content or ""),
                    r_abs_err = r_abs.is_error == true,
                    r_abs_content = tostring(r_abs.content or ""),
                    r_link_err = r_link.is_error == true,
                    r_link_content = tostring(r_link.content or ""),
                    r_safe_err = r_safe.is_error == true,
                    r_safe_content = tostring(r_safe.content or ""),
                    v_unknown_decision = v_unknown.decision,
                    v_local_home_decision = v_local_home.decision,
                }}
                "#,
                abs_ssh = abs_ssh.to_string_lossy(),
                abs_ssh_q = abs_ssh.to_string_lossy(),
                local_ssh_q = local_ssh.to_string_lossy(),
                rd = rd,
                rh = rh,
            ),
        )
        .await;

        let at_text = res_rule["at_text"].as_str().unwrap();
        assert!(!at_text.contains("REMOTE_SSH_KEY_SECRET"), "@path must block target ~/.ssh/id_test (tilde/abs/link): {at_text}");
        assert!(at_text.contains("REMOTE_HOME_SAFE"), "@~/safe.txt must attach: {at_text}");
        assert!(at_text.contains("REMOTE_DIR_OK"), "@ok.txt must attach: {at_text}");
        assert_eq!(res_rule["r_tilde_err"], true, "read ~/.ssh/id_test must be denied under full-access: {res_rule}");
        assert!(!res_rule["r_tilde_content"].as_str().unwrap().contains("REMOTE_SSH_KEY_SECRET"), "{res_rule}");
        assert!(res_rule["r_tilde_content"].as_str().unwrap().contains("forbidden by a permission rule"), "{res_rule}");
        assert_eq!(res_rule["r_abs_err"], true, "read abs .ssh/id_test must be denied under full-access: {res_rule}");
        assert!(!res_rule["r_abs_content"].as_str().unwrap().contains("REMOTE_SSH_KEY_SECRET"), "{res_rule}");
        assert_eq!(res_rule["r_link_err"], true, "read link_to_ssh must be denied under full-access: {res_rule}");
        assert!(!res_rule["r_link_content"].as_str().unwrap().contains("REMOTE_SSH_KEY_SECRET"), "{res_rule}");
        assert_eq!(res_rule["r_safe_err"], false, "read ~/safe.txt must succeed: {res_rule}");
        assert!(res_rule["r_safe_content"].as_str().unwrap().contains("REMOTE_HOME_SAFE"), "{res_rule}");
        assert_eq!(res_rule["v_unknown_decision"], "deny", "unknown remote home must fail closed: {res_rule}");
        assert_eq!(res_rule["v_local_home_decision"], "allow", "remote ~/.ssh/** must not match local home path: {res_rule}");
        h_rule.shutdown().await;

        // Case B: NO rules, preset `auto`: sensitive reminders use target home (including
        // ~/.ssh, ~/.config/mare/auth.json, symlinks, and bash command words).
        let h_sens = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "auto",
                        "rules": []
                    },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": launcher, "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;

        let res_sens = eval_json(
            &h_sens,
            &format!(
                r#"
                local E = C.cordis:get("environments")
                local P = C.cordis:get("policy")
                assert(E:resolve())
                local msg = {{
                    role = "user",
                    content = {{ {{ type = "text", text = "check @~/.ssh/id_test @{abs_ssh} @link_to_ssh @~/.config/mare/auth.json @link_to_auth @~/safe.txt" }} }},
                }}
                local out = C.cordis:get("bus"):waterfall("input/transform", msg) or msg
                local at_text = ""
                for _, b in ipairs(out.content or {{}}) do
                    if b.type == "text" then at_text = at_text .. "\n" .. b.text end
                end
                local v_bash = P:decide("tool/before", {{
                    {{ id = "b1", name = "bash", arguments = {{ command = "cat ~/.ssh/id_test" }}, cwd = {rd:?} }},
                    {{
                        side_effect = "write",
                        command_tool = true,
                        command = {{ shell = "bash", arg = "command" }},
                        unconfined = true,
                        environment = "dev-box",
                        environment_home = {rh:?},
                        access_state = "unknown",
                    }},
                }})
                local v_safe_bash = P:decide("tool/before", {{
                    {{ id = "b2", name = "bash", arguments = {{ command = "cat ~/safe.txt" }}, cwd = {rd:?} }},
                    {{
                        side_effect = "write",
                        command_tool = true,
                        command = {{ shell = "bash", arg = "command" }},
                        unconfined = true,
                        environment = "dev-box",
                        environment_home = {rh:?},
                        access_state = "unknown",
                    }},
                }})
                local v_allow_check = P:decide("tool/before", {{
                    {{ id = "a1", name = "read", arguments = {{ path = "~/safe.txt" }}, cwd = {rd:?} }},
                    {{
                        side_effect = "read",
                        read_only = true,
                        unconfined = true,
                        environment = "dev-box",
                        environment_home = {rh:?},
                        access_state = "declared",
                        access = {{ {{ kind = "file", op = "read", path = {safe_q:?}, logical = {safe_q:?}, physical = {safe_q:?}, target = "dev-box", recursive = false }} }},
                    }},
                }})
                return {{
                    at_text = at_text,
                    v_bash_decision = v_bash.decision,
                    v_bash_reason = tostring(v_bash.reason or ""),
                    v_safe_bash_reason = tostring(v_safe_bash.reason or ""),
                    v_allow_decision = v_allow_check.decision,
                }}
                "#,
                abs_ssh = abs_ssh.to_string_lossy(),
                safe_q = remote_home.path().join("safe.txt").to_string_lossy(),
                rd = rd,
                rh = rh,
            ),
        )
        .await;

        let s_text = res_sens["at_text"].as_str().unwrap();
        assert!(!s_text.contains("REMOTE_SSH_KEY_SECRET"), "sensitive reminder must block target .ssh (tilde/abs/link): {s_text}");
        assert!(!s_text.contains("REMOTE_MARE_AUTH"), "sensitive reminder must block target ~/.config/mare/auth.json (tilde/link): {s_text}");
        assert!(s_text.contains("REMOTE_HOME_SAFE"), "safe file under target home must attach: {s_text}");
        assert_eq!(res_sens["v_bash_decision"], "ask", "remote bash cat ~/.ssh/id_test must ask: {res_sens}");
        let bash_reason = res_sens["v_bash_reason"].as_str().unwrap();
        assert!(bash_reason.contains("credential path reminder"), "remote bash must raise credential path reminder: {bash_reason}");
        assert!(!bash_reason.contains(&lh), "remote bash reminder must NOT use local home: {bash_reason}");
        assert!(!res_sens["v_safe_bash_reason"].as_str().unwrap().contains("credential path reminder"), "safe bash must not trigger reminder: {res_sens}");
        assert_eq!(res_sens["v_allow_decision"], "ask", "unconfined remote read with no env-scoped allow must still ask: {res_sens}");

        h_sens.shutdown().await;

        // Case C: prove bash `~` expansion uses target home (not local home) via sensitive.patterns.
        let remote_only_pat = remote_home.path().join("only_remote_secret.txt");
        let local_only_pat = env.home.path().join("only_local_secret.txt");
        let h_pat = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "auto",
                        "rules": [],
                        "sensitive": {
                            "enabled": true,
                            "patterns": [remote_only_pat, local_only_pat]
                        }
                    },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": launcher, "cwd": remote_dir.path() }
                        }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        let res_pat = eval_json(
            &h_pat,
            &format!(
                r#"
                local P = C.cordis:get("policy")
                local function ask_bash(cmd)
                    local v = P:decide("tool/before", {{
                        {{ id = "p", name = "bash", arguments = {{ command = cmd }}, cwd = {rd:?} }},
                        {{
                            side_effect = "write",
                            command_tool = true,
                            command = {{ shell = "bash", arg = "command" }},
                            unconfined = true,
                            environment = "dev-box",
                            environment_home = {rh:?},
                            access_state = "unknown",
                        }},
                    }})
                    return tostring(v.reason or "")
                end
                return {{
                    remote_hit = ask_bash("cat ~/only_remote_secret.txt"),
                    local_miss = ask_bash("cat ~/only_local_secret.txt"),
                }}
                "#,
                rd = rd,
                rh = rh,
            ),
        )
        .await;
        assert!(res_pat["remote_hit"].as_str().unwrap().contains("credential path reminder"), "bash ~ must expand to target home: {res_pat}");
        assert!(!res_pat["local_miss"].as_str().unwrap().contains("credential path reminder"), "bash ~ must NOT expand to local home: {res_pat}");
        h_pat.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_fix3_unknown_home_bash_rule_cwd_env_exempt_and_symlinked_roots() {
    local(async {
        let env = TestEnv::new().await;
        let real_home = tempfile::tempdir().unwrap();
        let real_cwd = tempfile::tempdir().unwrap();
        let link_parent = tempfile::tempdir().unwrap();
        let link_home = link_parent.path().join("home-link");
        let link_cwd = link_parent.path().join("cwd-link");
        std::os::unix::fs::symlink(real_home.path(), &link_home).unwrap();
        std::os::unix::fs::symlink(real_cwd.path(), &link_cwd).unwrap();

        std::fs::create_dir_all(real_home.path().join(".ssh")).unwrap();
        std::fs::create_dir_all(real_home.path().join("proj")).unwrap();
        std::fs::create_dir_all(real_cwd.path().join("local_proj")).unwrap();
        std::fs::write(real_home.path().join(".ssh/config"), "SSH_CONFIG_OK\n").unwrap();
        std::fs::write(real_home.path().join(".ssh/id_test"), "SSH_KEY_SECRET\n").unwrap();
        std::fs::write(real_home.path().join("proj/hello.txt"), "SYMLINK_HOME_OK\n").unwrap();
        std::fs::write(real_cwd.path().join("local_proj/hi.txt"), "SYMLINK_CWD_OK\n").unwrap();
        std::os::unix::fs::symlink(real_home.path().join(".ssh"), real_cwd.path().join("link_ssh_dir")).unwrap();

        let bin = mare_bin();
        let launcher =
            json!(["sh", "-c", "HOME=\"$1\" exec \"$2\" exec-server --stdio", "launcher", &link_home, bin]);
        let rh = link_home.to_string_lossy().into_owned();
        let lh = env.home.path().to_string_lossy().into_owned();
        let rc = link_cwd.to_string_lossy().into_owned();
        let local_only_pat = env.home.path().join("only_local_secret.txt");

        // 1) Unknown remote home + bash (no path rules so sensitive.lua runs).
        let h_unknown = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "auto",
                        "rules": [],
                        "sensitive": { "enabled": true, "patterns": [local_only_pat] }
                    },
                    "environments": {
                        "default": "dev-box",
                        "list": { "dev-box": { "command": launcher.clone(), "cwd": &link_cwd } }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        let res_unknown = eval_json(
            &h_unknown,
            &format!(
                r#"
                local P = C.cordis:get("policy")
                local function bash_unknown(cmd)
                    local v = P:decide("tool/before", {{
                        {{ id = "bu", name = "bash", arguments = {{ command = cmd }}, cwd = {rc:?} }},
                        {{
                            side_effect = "write",
                            command_tool = true,
                            command = {{ shell = "bash", arg = "command" }},
                            unconfined = true,
                            environment = "dev-box",
                            environment_cwd = {rc:?},
                            access_state = "unknown",
                        }},
                    }})
                    return tostring(v.reason or "")
                end
                return {{
                    ssh = bash_unknown("cat ~/.ssh/id_test"),
                    local_pat = bash_unknown("cat ~/only_local_secret.txt"),
                }}
                "#,
                rc = rc,
            ),
        )
        .await;
        assert!(
            res_unknown["ssh"].as_str().unwrap().contains("credential path reminder"),
            "unknown remote home bash must still trigger ~/.ssh reminder: {res_unknown}"
        );
        assert!(
            !res_unknown["local_pat"].as_str().unwrap().contains("credential path reminder"),
            "unknown remote home bash must NOT fall back to local home: {res_unknown}"
        );
        h_unknown.shutdown().await;

        // 2) Rule cwd checks (argv_match, tool_rule, unanalyzable command, relative session cwd).
        let h_cwd = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "auto",
                        "rules": [
                            { "argv": ["rm"], "cwd": "~/prod/**", "decision": "forbidden" },
                            { "tool": "read", "cwd": "~/secret_tool/**", "decision": "forbidden" },
                            { "argv": ["curl"], "cwd": "~/net_block/**", "decision": "forbidden" },
                            { "argv": ["echo"], "cwd": "sub/**", "decision": "forbidden" }
                        ]
                    },
                    "environments": {
                        "default": "dev-box",
                        "list": { "dev-box": { "command": launcher.clone(), "cwd": &link_cwd } }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        let res_cwd = eval_json(
            &h_cwd,
            &format!(
                r#"
                local P = C.cordis:get("policy")
                local function bash_at(cmd, dir)
                    return P:decide("tool/before", {{
                        {{ id = "ba", name = "bash", arguments = {{ command = cmd }}, cwd = dir }},
                        {{
                            side_effect = "write",
                            command_tool = true,
                            command = {{ shell = "bash", arg = "command" }},
                            unconfined = true,
                            environment = "dev-box",
                            environment_home = {rh:?},
                            environment_cwd = {rc:?},
                            access_state = "unknown",
                        }},
                    }}).decision
                end
                local v_tool_cwd = P:decide("tool/before", {{
                    {{ id = "tc", name = "read", arguments = {{ path = "x" }}, cwd = {rh:?} .. "/secret_tool" }},
                    {{
                        side_effect = "read",
                        read_only = true,
                        unconfined = true,
                        environment = "dev-box",
                        environment_home = {rh:?},
                        environment_cwd = {rc:?},
                        access_state = "unknown",
                    }},
                }}).decision
                return {{
                    rm_remote_prod = bash_at("rm foo", {rh:?} .. "/prod"),
                    rm_local_prod = bash_at("rm foo", {lh:?} .. "/prod"),
                    curl_unanalyzable = bash_at("curl $(echo hi)", {rh:?} .. "/net_block"),
                    echo_rel_sub = bash_at("echo hi", {rc:?} .. "/sub"),
                    tool_cwd = v_tool_cwd,
                }}
                "#,
                rc = rc,
                rh = rh,
                lh = lh,
            ),
        )
        .await;
        assert_eq!(res_cwd["rm_remote_prod"], "deny", "rm in target ~/prod must be denied: {res_cwd}");
        assert_ne!(res_cwd["rm_local_prod"], "deny", "rm in local ~/prod must NOT match target ~/prod rule: {res_cwd}");
        assert_eq!(res_cwd["curl_unanalyzable"], "deny", "unanalyzable curl in target ~/net_block must be denied: {res_cwd}");
        assert_eq!(res_cwd["echo_rel_sub"], "deny", "echo in remote session sub/ must match relative cwd rule: {res_cwd}");
        assert_eq!(res_cwd["tool_cwd"], "deny", "read in target ~/secret_tool must be denied by tool_rule cwd: {res_cwd}");
        h_cwd.shutdown().await;

        // 4) Nonexistent file under symlink -> ~/.ssh via tools/access.lua + policy,
        // 5) symlinked home and symlinked cwd allow rules.
        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "auto",
                        "rules": [
                            { "path": "~/.ssh/**", "decision": "forbidden" },
                            { "path": "~/proj/**", "env": "dev-box", "decision": "allow" },
                            { "path": "local_proj/**", "env": "dev-box", "decision": "allow" }
                        ]
                    },
                    "environments": {
                        "default": "dev-box",
                        "list": { "dev-box": { "command": launcher.clone(), "cwd": &link_cwd } }
                    }
                }
            }),
            json!({ "no_session": true }),
            true,
        )
        .await;
        let expected_home = dunce::canonicalize(real_home.path()).unwrap();
        let expected_ssh = expected_home.join(".ssh/new_key");
        let res = eval_json(
            &h,
            &format!(
                r#"
                local E = C.cordis:get("environments")
                local P = C.cordis:get("policy")
                local target = assert(E:resolve())

                -- (4) evaluate remote write access for missing file inside symlink -> ~/.ssh.
                local access = require("tools.access")({{
                    results = {{ clone = function(v) return mare.json.decode(mare.json.encode(v)) end }},
                }})
                local ev = access.evaluate(
                    {{ access = function(args) return {{ {{ kind = "file", op = "write", path = args.path, recursive = false }} }} end }},
                    {{ path = "link_ssh_dir/new_key" }},
                    {rc:?},
                    target
                )
                local w_verdict = P:decide("tool/before", {{
                    {{ id = "w1", name = "write", arguments = {{ path = "link_ssh_dir/new_key" }}, cwd = {rc:?} }},
                    {{
                        side_effect = "write",
                        unconfined = true,
                        environment = "dev-box",
                        environment_home = {rh:?},
                        environment_real_home = {real_rh:?},
                        environment_cwd = {rc:?},
                        access_state = ev.state,
                        access = ev.entries,
                    }},
                }})

                -- (5) @path with symlinked home and symlinked cwd allow rules.
                local msg = {{
                    role = "user",
                    content = {{ {{ type = "text", text = "see @~/proj/hello.txt @local_proj/hi.txt" }} }},
                }}
                local out = C.cordis:get("bus"):waterfall("input/transform", msg) or msg
                local at_allow = ""
                for _, b in ipairs(out.content or {{}}) do
                    if b.type == "text" then at_allow = at_allow .. "\n" .. b.text end
                end

                return {{
                    physical = ev.entries[1] and ev.entries[1].physical or "",
                    write_decision = w_verdict.decision,
                    write_reason = tostring(w_verdict.reason or ""),
                    at_allow = at_allow,
                }}
                "#,
                rc = rc,
                rh = rh,
                real_rh = expected_home.to_string_lossy(),
            ),
        )
        .await;
        assert_eq!(
            res["physical"].as_str().unwrap(),
            expected_ssh.to_string_lossy().as_ref(),
            "access.evaluate must resolve nearest existing symlink parent for missing file: {res}"
        );
        assert_eq!(res["write_decision"], "deny", "write to link_ssh_dir/new_key must be denied: {res}");
        assert!(
            res["write_reason"].as_str().unwrap().contains("forbidden by a permission rule"),
            "write denial must come from permission rule: {res}"
        );
        assert!(!real_home.path().join(".ssh/new_key").exists(), "forbidden write must not create new_key");
        assert!(res["at_allow"].as_str().unwrap().contains("SYMLINK_HOME_OK"), "symlinked home allow rule must attach: {res}");
        assert!(res["at_allow"].as_str().unwrap().contains("SYMLINK_CWD_OK"), "symlinked cwd allow rule must attach: {res}");
        h.shutdown().await;

        // (3) sensitive_exempt: env-matching allow rule exempts literal ~/.ssh/config;
        // omitted env and other env must NOT exempt it.
        for (rule_json, expect_attached, label) in [
            (
                json!({ "tool": "read", "path": "~/.ssh/config", "env": "dev-box", "decision": "allow" }),
                true,
                "matching env",
            ),
            (
                json!({ "tool": "read", "path": "~/.ssh/config", "decision": "allow" }),
                false,
                "omitted env",
            ),
            (
                json!({ "tool": "read", "path": "~/.ssh/config", "env": "other-box", "decision": "allow" }),
                false,
                "other env",
            ),
        ] {
            let hx = new_host(
                &env,
                Mode::Print,
                json!({
                    "plugins": {
                        "permissions": {
                            "enabled": true,
                            "preset": "auto",
                            "rules": [rule_json]
                        },
                        "environments": {
                            "default": "dev-box",
                            "list": {
                                "dev-box": { "command": launcher.clone(), "cwd": &link_cwd }
                            }
                        }
                    }
                }),
                json!({ "no_session": true }),
                true,
            )
            .await;
            let ex = eval_json(
                &hx,
                r#"
                assert(C.cordis:get("environments"):resolve())
                local msg = { role = "user", content = { { type = "text", text = "check @~/.ssh/config @~/.ssh/id_test" } } }
                local out = C.cordis:get("bus"):waterfall("input/transform", msg) or msg
                local txt = ""
                for _, b in ipairs(out.content or {}) do
                    if b.type == "text" then txt = txt .. "\n" .. b.text end
                end
                return { text = txt }
                "#,
            )
            .await;
            let txt = ex["text"].as_str().unwrap();
            assert_eq!(
                txt.contains("SSH_CONFIG_OK"),
                expect_attached,
                "sensitive_exempt ({label}): {txt}"
            );
            assert!(!txt.contains("SSH_KEY_SECRET"), "id_test must stay blocked ({label}): {txt}");
            hx.shutdown().await;
        }
    })
    .await;
}

#[tokio::test]
async fn target_real_roots_cache_waits_for_answer_and_never_caches_failures() {
    local(async {
        let env = TestEnv::new().await;
        let h = new_host(&env, Mode::Print, json!({}), json!({ "no_session": true }), true).await;
        let res = eval_json(
            &h,
            r#"
            local target_mod = require("tools.target")
            local function make_env(opts)
                local target = {
                    epoch = function() return opts.epoch or 1 end,
                    info = function() return { home = opts.home } end,
                    fs = { realpath = opts.realpath },
                }
                return {
                    child_binding = function() return { env_id = "dev-box", cwd = opts.cwd, fingerprint = "fp1" } end,
                    resolve = function() return target end,
                }
            end

            -- 1) Concurrent calls while realpath(home) yields must both receive real_home,
            -- and the third call must reuse the cached answers without calling realpath again.
            local calls = 0
            local gate = mare.task.token()
            local envs1 = make_env({
                home = "/home/link",
                cwd = "/srv/link",
                realpath = function(p)
                    calls = calls + 1
                    if p == "/home/link" and calls == 1 then
                        mare.task.sleep(200, gate)
                        return "/data/home/real"
                    end
                    return p == "/home/link" and "/data/home/real" or "/data/srv/real"
                end,
            })
            local def = { name = "read", target = { "fs" } }
            local info1, info2, info3 = {}, {}, {}
            local done1, done2 = false, false
            mare.task.spawn(function()
                target_mod.prepare_guard(envs1, def, { name = "read", arguments = {} }, info1)
                done1 = true
            end)
            mare.task.sleep(20)
            mare.task.spawn(function()
                target_mod.prepare_guard(envs1, def, { name = "read", arguments = {} }, info2)
                done2 = true
            end)
            mare.task.sleep(20)
            gate:cancel()
            for _ = 1, 50 do
                if done1 and done2 then break end
                mare.task.sleep(10)
            end
            local calls_before = calls
            target_mod.prepare_guard(envs1, def, { name = "read", arguments = {} }, info3)

            -- 2) Failed realpath lookups must not stick for the rest of the epoch.
            local attempt = 0
            local envs2 = make_env({
                home = "/home/link",
                cwd = "/srv/link",
                realpath = function(p)
                    attempt = attempt + 1
                    if attempt <= 2 then
                        return nil, "timed out", "ENV_OFFLINE"
                    end
                    return p == "/home/link" and "/data/home/real" or "/data/srv/real"
                end,
            })
            local fail_info, retry_info = {}, {}
            target_mod.prepare_guard(envs2, def, { name = "read", arguments = {} }, fail_info)
            target_mod.prepare_guard(envs2, def, { name = "read", arguments = {} }, retry_info)

            return {
                both_done = done1 and done2,
                h1 = info1.environment_real_home,
                h2 = info2.environment_real_home,
                h3 = info3.environment_real_home,
                c1 = info1.environment_real_cwd,
                c2 = info2.environment_real_cwd,
                c3 = info3.environment_real_cwd,
                reused_cache = calls == calls_before,
                fail_h = fail_info.environment_real_home,
                fail_c = fail_info.environment_real_cwd,
                retry_h = retry_info.environment_real_home,
                retry_c = retry_info.environment_real_cwd,
            }
            "#,
        )
        .await;
        assert_eq!(res["both_done"], true, "{res}");
        assert_eq!(res["h1"], "/data/home/real", "{res}");
        assert_eq!(res["h2"], "/data/home/real", "concurrent call must get real_home: {res}");
        assert_eq!(res["h3"], "/data/home/real", "{res}");
        assert_eq!(res["c1"], "/data/srv/real", "{res}");
        assert_eq!(res["c2"], "/data/srv/real", "{res}");
        assert_eq!(res["c3"], "/data/srv/real", "{res}");
        assert_eq!(res["reused_cache"], true, "third call must reuse cached real roots: {res}");
        assert!(res["fail_h"].is_null(), "{res}");
        assert!(res["fail_c"].is_null(), "{res}");
        assert_eq!(res["retry_h"], "/data/home/real", "failed home lookup must not stick: {res}");
        assert_eq!(res["retry_c"], "/data/srv/real", "failed cwd lookup must not stick: {res}");
        h.shutdown().await;
    })
    .await;
}
