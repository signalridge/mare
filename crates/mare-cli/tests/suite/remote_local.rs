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
