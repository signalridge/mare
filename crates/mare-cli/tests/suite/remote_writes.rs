//! Integration tests for P4: remote writes (`write`, `edit`, `apply_patch`), chunked
//! temp-and-rename writes, executor-side `expected_hash` & link checks, FIFO safety,
//! target-qualified read-before-edit keys, remote permissions/preview/sensitive/rules,
//! older-executor `ENV_UNSUPPORTED`, and remote `/rewind`.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mare_exec::client::{EnvCode, Launch, SandboxMode, WriteTargetOptions, connect};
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

fn raw_launch(argv: Vec<String>, cwd: &str, home: &Path) -> Launch {
    let var = |name: &str| (OsString::from(name), std::env::var_os(name).unwrap_or_default());
    Launch {
        argv,
        cwd: cwd.into(),
        sandbox: SandboxMode::Inherit,
        env: BTreeMap::new(),
        base_env: vec![var("PATH"), var("HOME"), ("MARE_HOME".into(), home.into()), var("MARE_TMPDIR")],
        connect_timeout: Launch::DEFAULT_CONNECT_TIMEOUT,
    }
}

#[tokio::test]
async fn remote_write_edit_patch_same_path_isolation_and_read_before_edit() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let remote_cwd = remote_dir.path().to_string_lossy().into_owned();
        let shared_name = "shared.txt";
        std::fs::write(env.cwd.join(shared_name), "LOCAL ORIGINAL\n").unwrap();
        std::fs::write(remote_dir.path().join(shared_name), "REMOTE ORIGINAL\n").unwrap();
        std::fs::write(remote_dir.path().join("patch_a.txt"), "alpha 1\n").unwrap();
        std::fs::write(remote_dir.path().join("patch_b.txt"), "beta 1\n").unwrap();
        std::fs::write(env.cwd.join("patch_a.txt"), "LOCAL PATCH A\n").unwrap();
        std::fs::write(env.cwd.join("patch_b.txt"), "LOCAL PATCH B\n").unwrap();

        let h_remote = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(None), "cwd": remote_cwd }
                        }
                    }
                }
            }),
            json!({}),
            true,
        )
        .await;

        let res = eval_json(
            &h_remote,
            &format!(
                r#"
                local T = C.cordis:get("tools")
                local function ex(call, opts)
                    opts = opts or {{}}
                    opts.on_state = function() return true end
                    return T:execute(call, opts)
                end
                -- 1. Edit without reading is refused (not_observed).
                local no_read = ex({{
                    id = "e0",
                    name = "edit",
                    arguments = {{ path = "{shared_name}", old_string = "REMOTE ORIGINAL", new_string = "BAD" }},
                }})
                -- 2. Local observation of the same path must NOT satisfy remote read-before-edit.
                T:observe({local_path:?})
                local after_local_obs = ex({{
                    id = "e0b",
                    name = "edit",
                    arguments = {{ path = "{shared_name}", old_string = "REMOTE ORIGINAL", new_string = "BAD" }},
                }})
                -- 3. Remote read satisfies remote edit only.
                local r = ex({{ id = "r1", name = "read", arguments = {{ path = "{shared_name}" }} }})
                local e1 = ex({{
                    id = "e1",
                    name = "edit",
                    arguments = {{ path = "{shared_name}", old_string = "REMOTE ORIGINAL", new_string = "REMOTE EDITED" }},
                }})
                -- 4. External change on target causes stale refusal on next edit.
                local E = C.cordis:get("environments")
                local tgt = E:resolve()
                return {{
                    no_read = no_read,
                    after_local_obs = after_local_obs,
                    r_content = r.content,
                    e1 = e1,
                    write_summary = T:get("write").summary({{ path = "{shared_name}", content = "x" }}),
                    edit_summary = T:get("edit").summary({{ path = "{shared_name}", old_string = "a", new_string = "b" }}),
                }}
                "#,
                local_path = env.cwd.join(shared_name).to_string_lossy(),
            ),
        )
        .await;

        assert_eq!(res["no_read"]["is_error"], true);
        assert!(res["no_read"]["content"].as_str().unwrap().contains("not_observed"));
        assert_eq!(res["after_local_obs"]["is_error"], true);
        assert!(res["after_local_obs"]["content"].as_str().unwrap().contains("not_observed"));
        assert!(res["r_content"].as_str().unwrap().contains("REMOTE ORIGINAL"));
        assert!(res["e1"]["is_error"].is_null(), "edit failed: {}", res["e1"]);
        assert_eq!(res["write_summary"], "Write(dev-box:shared.txt)");
        assert_eq!(res["edit_summary"], "Edit(dev-box:shared.txt)");
        assert_eq!(std::fs::read_to_string(env.cwd.join(shared_name)).unwrap(), "LOCAL ORIGINAL\n");
        assert_eq!(std::fs::read_to_string(remote_dir.path().join(shared_name)).unwrap(), "REMOTE EDITED\n");

        // External modification on target -> stale refusal on edit & write.
        std::fs::write(remote_dir.path().join(shared_name), "OUTSIDE CHANGE\n").unwrap();
        let stale = eval_json(
            &h_remote,
            &format!(
                r#"
                local T = C.cordis:get("tools")
                local function ex(call, opts)
                    opts = opts or {{}}
                    opts.on_state = function() return true end
                    return T:execute(call, opts)
                end
                local e_stale = ex({{
                    id = "e2",
                    name = "edit",
                    arguments = {{ path = "{shared_name}", old_string = "REMOTE EDITED", new_string = "NO" }},
                }})
                local w_stale = ex({{
                    id = "w2",
                    name = "write",
                    arguments = {{ path = "{shared_name}", content = "NO" }},
                }})
                -- Same absolute path as local file: write ONLY touches remote.
                ex({{ id = "r_p1", name = "read", arguments = {{ path = "patch_a.txt" }} }})
                ex({{ id = "r_p2", name = "read", arguments = {{ path = "patch_b.txt" }} }})
                local patch = "*** Begin Patch\n*** Update File: patch_a.txt\n*** Move to: patch_a_moved.txt\n@@\n-alpha 1\n+alpha 2\n*** Delete File: patch_b.txt\n*** Add File: patch_c.txt\n+gamma 1\n*** End Patch\n"
                local p_res = ex({{ id = "p1", name = "apply_patch", arguments = {{ input = patch }} }})
                -- Concurrent edits on the same remote file serialize cleanly.
                ex({{ id = "rc", name = "read", arguments = {{ path = "patch_c.txt" }} }})
                local t1 = mare.task.spawn(function()
                    return ex({{ id = "c1", name = "write", arguments = {{ path = "patch_c.txt", content = "one\n" }} }})
                end)
                local t2 = mare.task.spawn(function()
                    return ex({{ id = "c2", name = "write", arguments = {{ path = "patch_c.txt", content = "two\n" }} }})
                end)
                local c1 = t1:wait()
                local c2 = t2:wait()
                return {{ e_stale = e_stale, w_stale = w_stale, p_res = p_res, c1 = c1, c2 = c2 }}
                "#
            ),
        )
        .await;

        assert_eq!(stale["e_stale"]["is_error"], true);
        assert!(stale["e_stale"]["content"].as_str().unwrap().contains("stale"));
        assert_eq!(stale["w_stale"]["is_error"], true);
        assert!(stale["w_stale"]["content"].as_str().unwrap().contains("stale"));
        assert!(stale["p_res"]["is_error"].is_null(), "apply_patch failed: {}", stale["p_res"]);
        assert!(!remote_dir.path().join("patch_a.txt").exists());
        assert_eq!(std::fs::read_to_string(remote_dir.path().join("patch_a_moved.txt")).unwrap(), "alpha 2\n");
        assert!(!remote_dir.path().join("patch_b.txt").exists());
        assert!(remote_dir.path().join("patch_c.txt").exists());
        // Local files with the exact same names remain untouched.
        assert_eq!(std::fs::read_to_string(env.cwd.join("patch_a.txt")).unwrap(), "LOCAL PATCH A\n");
        assert_eq!(std::fs::read_to_string(env.cwd.join("patch_b.txt")).unwrap(), "LOCAL PATCH B\n");
        assert!(!env.cwd.join("patch_a_moved.txt").exists());
        assert!(!env.cwd.join("patch_c.txt").exists());
        // One concurrent write succeeded, and the second either saw stale or ran cleanly after (no torn file).
        let c1_ok = stale["c1"]["is_error"].is_null();
        let c2_ok = stale["c2"]["is_error"].is_null();
        assert!(c1_ok || c2_ok, "at least one concurrent edit must succeed: {stale}");
        let final_c = std::fs::read_to_string(remote_dir.path().join("patch_c.txt")).unwrap();
        assert!(final_c == "one\n" || final_c == "two\n", "unexpected final content: {final_c:?}");

        h_remote.shutdown().await;
    })
    .await;
}

// Codex codex-rs/exec-server/tests/file_system_unix.rs:469 (writes reject a FIFO without blocking)
#[tokio::test]
async fn remote_write_modes_symlinks_hardlinks_fifo_expected_hash_and_limits() {
    local(async {
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_string_lossy().into_owned();
        let handle = connect(
            "dev-box",
            raw_launch([mare_bin(), "exec-server", "--stdio"].map(String::from).to_vec(), &cwd, home.path()),
        );
        let conn = handle.open().await.unwrap();
        for m in ["fs/write", "fs/mkdir", "fs/remove", "fs/rename"] {
            assert!(conn.has_method(m), "initialize must advertise {m}: {:?}", conn.info().methods);
        }

        // 1. Executable mode bits preserved on overwrite.
        let exe = dir.path().join("run.sh");
        let exe_s = exe.to_string_lossy().into_owned();
        std::fs::write(&exe, "#!/bin/sh\necho 1\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        conn.write_file(
            &exe_s,
            b"#!/bin/sh\necho 2\n",
            &WriteTargetOptions { atomic: true, ..Default::default() },
            |_| {},
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(std::fs::metadata(&exe).unwrap().permissions().mode() & 0o777, 0o755);

        // 2. Executor-side expected_hash refuses stale update right before rename.
        let err = conn
            .write_file(
                &exe_s,
                b"BAD",
                &WriteTargetOptions { atomic: true, expected_hash: Some("0".repeat(64)), ..Default::default() },
                |_| {},
                |_| {},
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind(), Some("stale"), "expected stale error: {err:?}");
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "#!/bin/sh\necho 2\n");

        // 3. Symlink refused by no_follow on direct atomic write (Lua resolves symlink target first).
        let real = dir.path().join("real.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&real, "old").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let sym_err = conn
            .write_file(
                &link.to_string_lossy(),
                b"new",
                &WriteTargetOptions { atomic: true, no_follow: true, ..Default::default() },
                |_| {},
                |_| {},
            )
            .await
            .unwrap_err();
        assert_eq!(sym_err.kind(), Some("denied"), "expected denied on symlink: {sym_err:?}");
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());

        // 4. Hard link rewritten in place keeps link intact.
        let h1 = dir.path().join("h1.txt");
        let h2 = dir.path().join("h2.txt");
        std::fs::write(&h1, "v1").unwrap();
        std::fs::hard_link(&h1, &h2).unwrap();
        conn.write_file(
            &h1.to_string_lossy(),
            b"v2",
            &WriteTargetOptions { atomic: false, ..Default::default() },
            |_| {},
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&h2).unwrap(), "v2");

        // 5. FIFO write rejects without blocking.
        let fifo = dir.path().join("pipe");
        let status = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success());
        let fifo_res = tokio::time::timeout(
            Duration::from_secs(5),
            conn.write_file(
                &fifo.to_string_lossy(),
                b"data",
                &WriteTargetOptions { atomic: false, ..Default::default() },
                |_| {},
                |_| {},
            ),
        )
        .await
        .expect("FIFO write must not block");
        assert!(fifo_res.is_err(), "FIFO write must fail");
        assert_eq!(fifo_res.unwrap_err().kind(), Some("io_failed"));

        // 6. Special paths (spaces, quotes, non-ASCII), CRLF, missing trailing newline, non-UTF-8.
        let weird = dir.path().join("dir '日本語' space/file \"name\".bin");
        let raw_bytes: Vec<u8> = vec![0xff, 0x00, b'a', b'\r', b'\n', b'z'];
        conn.write_file(
            &weird.to_string_lossy(),
            &raw_bytes,
            &WriteTargetOptions { atomic: true, create_new: true, ..Default::default() },
            |_| {},
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&weird).unwrap(), raw_bytes);

        // 7. 32 MiB + 1 byte refused as too_large.
        let oversized = vec![b'x'; (32 * 1024 * 1024) + 1];
        let big_err = conn
            .write_file(
                &dir.path().join("huge.bin").to_string_lossy(),
                &oversized,
                &WriteTargetOptions { atomic: true, ..Default::default() },
                |_| {},
                |_| {},
            )
            .await
            .unwrap_err();
        assert_eq!(big_err.kind(), Some("too_large"), "expected too_large: {big_err:?}");

        // 8. Multi-chunk (> 1 MiB) write lands whole.
        let multi: Vec<u8> = (0..(2 * 1024 * 1024 + 12345)).map(|i| (i % 251) as u8).collect();
        let multi_path = dir.path().join("multi.bin");
        conn.write_file(
            &multi_path.to_string_lossy(),
            &multi,
            &WriteTargetOptions { atomic: true, ..Default::default() },
            |_| {},
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&multi_path).unwrap(), multi);

        handle.close();
    })
    .await;
}

#[tokio::test]
async fn remote_write_kill_mid_chunk_leaves_old_file_and_cleans_temp_on_reconnect() {
    local(async {
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_string_lossy().into_owned();
        let target = dir.path().join("important.bin");
        let original = b"KEEP ME INTACT".to_vec();
        std::fs::write(&target, &original).unwrap();

        // Launcher proxy: on the first run (marker absent), forward the first `fs/write` chunk
        // to the real executor, wait briefly for the response, then SIGKILL the executor before
        // chunk 2 can arrive. On reconnect (marker present), exec the real executor cleanly.
        let flag = dir.path().join("killed-once");
        let proxy = dir.path().join("proxy.py");
        let proxy_src = format!(
            r#"#!/usr/bin/env python3
import os, signal, subprocess, sys, threading
flag = {flag:?}
if os.path.exists(flag):
    os.execv(sys.argv[1], sys.argv[1:])
open(flag, "w").close()
p = subprocess.Popen(sys.argv[1:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
wrote = 0
def pump_out():
    for line in p.stdout:
        sys.stdout.buffer.write(line)
        sys.stdout.buffer.flush()
threading.Thread(target=pump_out, daemon=True).start()
for line in sys.stdin.buffer:
    p.stdin.write(line)
    p.stdin.flush()
    if b'"method":"fs/write"' in line:
        wrote += 1
        if wrote >= 2:
            os.kill(p.pid, signal.SIGKILL)
            break
p.wait()
"#,
            flag = flag.to_string_lossy()
        );
        std::fs::write(&proxy, proxy_src).unwrap();
        std::fs::set_permissions(&proxy, std::fs::Permissions::from_mode(0o755)).unwrap();

        let handle = connect(
            "dev-box",
            raw_launch(
                vec![proxy.to_string_lossy().into_owned(), mare_bin().into(), "exec-server".into(), "--stdio".into()],
                &cwd,
                home.path(),
            ),
        );
        let conn = handle.open().await.unwrap();
        let big = vec![b'N'; 2 * 1024 * 1024 + 500];
        let err = conn
            .write_file(
                &target.to_string_lossy(),
                &big,
                &WriteTargetOptions { atomic: true, ..Default::default() },
                |tmp| handle.record_orphan_temp(tmp.to_owned()),
                |tmp| handle.clear_orphan_temp(tmp),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some(EnvCode::Lost.as_str()), "mid-chunk kill must report ENV_LOST: {err:?}");
        assert_eq!(std::fs::read(&target).unwrap(), original, "original file must remain untouched");
        // Verify a temp file was staged before the kill.
        let temps_before: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".mare-tmp-"))
            .collect();
        assert!(!temps_before.is_empty(), "expected staged temp file left by SIGKILL");

        // Reconnect: orphan temp cleanup must remove the leftover temp file automatically.
        let conn2 = handle.open().await.unwrap();
        conn2.stat(&target.to_string_lossy()).await.unwrap();
        wait_until(WAIT_SECS, "orphan temp file removed after reconnect", || async {
            std::fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().starts_with(".mare-tmp-"))
        })
        .await;
        assert_eq!(std::fs::read(&target).unwrap(), original);

        handle.close();
    })
    .await;
}

#[tokio::test]
async fn remote_rewind_restores_edits_creates_removes_and_fails_truthfully_when_offline_or_changed() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let remote_cwd = remote_dir.path().to_string_lossy().into_owned();
        let edited_path = remote_dir.path().join("edit_me.txt");
        let created_path = remote_dir.path().join("created.txt");
        let deleted_path = remote_dir.path().join("run.sh");
        let local_same = env.cwd.join("edit_me.txt");
        std::fs::write(&local_same, "LOCAL MUST NOT CHANGE\n").unwrap();
        std::fs::write(&edited_path, "v1\n").unwrap();
        std::fs::write(&deleted_path, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&deleted_path, std::fs::Permissions::from_mode(0o750)).unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(None), "cwd": remote_cwd }
                        }
                    }
                }
            }),
            json!({}),
            true,
        )
        .await;

        let res = eval_json(
            &h,
            r#"
            local T = C.cordis:get("tools")
            local CH = C.cordis:get("changes")
            local function ex(call)
                return T:execute(call, { on_state = function() return true end })
            end
            mare.snapshot.begin_turn("t1")
            ex({ id = "r1", name = "read", arguments = { path = "edit_me.txt" } })
            ex({ id = "e1", name = "edit", arguments = { path = "edit_me.txt", old_string = "v1", new_string = "v2" } })
            ex({ id = "w1", name = "write", arguments = { path = "created.txt", content = "new file\n" } })
            ex({ id = "r2", name = "read", arguments = { path = "run.sh" } })
            local patch = "*** Begin Patch\n*** Delete File: run.sh\n*** End Patch\n"
            local pd = ex({ id = "d1", name = "apply_patch", arguments = { input = patch } })
            return { pd = pd, turns = mare.snapshot.turns() }
            "#,
        )
        .await;
        assert!(res["pd"]["is_error"].is_null(), "delete patch failed: {}", res["pd"]);
        assert_eq!(std::fs::read_to_string(&edited_path).unwrap(), "v2\n");
        assert!(created_path.exists());
        assert!(!deleted_path.exists());

        // External edit causes conflict in preflight (nothing touched on target).
        std::fs::write(&edited_path, "OUTSIDE\n").unwrap();
        let conflict = eval_json(
            &h,
            r#"
            local CH = C.cordis:get("changes")
            return CH:rewind("t1", {})
            "#,
        )
        .await;
        assert_eq!(conflict["conflicts"].as_array().unwrap().len(), 1, "expected conflict: {conflict}");
        assert!(conflict["conflicts"][0].as_str().unwrap().starts_with("dev-box:"));
        assert!(conflict["restored"].as_array().unwrap().is_empty());
        assert!(created_path.exists(), "preflight must not delete created file before force");

        // Forced rewind restores edited file, removes created file, restores deleted file with mode 0o750.
        let rewound = eval_json(
            &h,
            r#"
            local CH = C.cordis:get("changes")
            return CH:rewind("t1", { force = true })
            "#,
        )
        .await;
        assert_eq!(rewound["restored"].as_array().unwrap().len(), 3, "expected 3 restored: {rewound}");
        for item in rewound["restored"].as_array().unwrap() {
            assert!(item.as_str().unwrap().starts_with("dev-box:"), "restored must name env: {item}");
        }
        assert_eq!(std::fs::read_to_string(&edited_path).unwrap(), "v1\n");
        assert!(!created_path.exists());
        assert_eq!(std::fs::read_to_string(&deleted_path).unwrap(), "#!/bin/sh\necho hi\n");
        assert_eq!(std::fs::metadata(&deleted_path).unwrap().permissions().mode() & 0o777, 0o750);
        assert_eq!(std::fs::read_to_string(&local_same).unwrap(), "LOCAL MUST NOT CHANGE\n");

        // Rewind with missing/mismatched target reports failure and never counts as restored.
        let failed = eval_json(
            &h,
            r#"
            return mare.snapshot.restore("t1", { force = true, targets = {} })
            "#,
        )
        .await;
        assert!(
            failed["restored"].as_array().unwrap().is_empty(),
            "must never count missing target as restored: {failed}"
        );
        assert_eq!(failed["failed"].as_array().unwrap().len(), 3, "expected 3 failed: {failed}");
        for item in failed["failed"].as_array().unwrap() {
            assert!(item["path"].as_str().unwrap().starts_with("dev-box:"));
            assert!(item["error"].as_str().unwrap().contains("not available"));
        }

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_permissions_preview_sensitive_realpath_rules_and_older_executor() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let remote_cwd = remote_dir.path().to_string_lossy().into_owned();
        let secret = remote_dir.path().join("real_secret.txt");
        let link = remote_dir.path().join("alias.txt");
        std::fs::write(&secret, "secret\n").unwrap();
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        std::fs::write(remote_dir.path().join("app.txt"), "hello\n").unwrap();
        std::fs::write(remote_dir.path().join(".env"), "KEY=1\n").unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "auto",
                        "rules": [
                            { "env": "dev-box", "op": "write", "path": format!("{}/real_secret.txt", remote_cwd), "decision": "forbidden" },
                            { "op": "write", "path": format!("{}/app.txt", remote_cwd), "decision": "allow" }
                        ]
                    },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(None), "cwd": remote_cwd }
                        }
                    }
                }
            }),
            json!({}),
            true,
        )
        .await;

        let res = eval_json(
            &h,
            r#"
            local T = C.cordis:get("tools")
            local function ex(call, opts)
                opts = opts or {}
                opts.on_state = function() return true end
                return T:execute(call, opts)
            end
            -- 1. Remote write asks under auto, dialog names environment, and preview diff names dev-box:app.txt
            -- (local allow rule without env must NOT auto-allow remote write).
            ex({ id = "r1", name = "read", arguments = { path = "app.txt" } }, {
                approve = function() return { decision = "allow" } end
            })
            local saw_env, saw_reason, saw_preview_path
            local w_res = ex({ id = "w1", name = "write", arguments = { path = "app.txt", content = "world\n" } }, {
                approve = function(_call, info, verdict)
                    saw_env = info.environment
                    saw_reason = verdict.reason
                    if info.approval_detail and info.approval_detail.preview and info.approval_detail.preview[1] then
                        saw_preview_path = info.approval_detail.preview[1].path
                    end
                    return { decision = "allow" }
                end
            })
            -- 2. Forbidden rule on real_secret.txt matches through alias.txt symlink on target.
            local sym_res = ex({ id = "ws", name = "write", arguments = { path = "alias.txt", content = "nope\n" } }, {
                approve = function() return { decision = "allow" } end
            })
            -- 3. Sensitive filename (.env) triggers credential path reminder on remote write.
            local env_reason
            local env_res = ex({ id = "we", name = "write", arguments = { path = ".env", content = "KEY=2\n" } }, {
                approve = function(_call, _info, verdict)
                    env_reason = verdict.reason
                    return { decision = "deny" }
                end
            })
            return {
                saw_env = saw_env,
                saw_reason = saw_reason,
                saw_preview_path = saw_preview_path,
                w_res = w_res,
                sym_res = sym_res,
                env_reason = env_reason,
                env_res = env_res,
            }
            "#,
        )
        .await;

        assert_eq!(res["saw_env"], "dev-box");
        assert!(res["saw_reason"].as_str().unwrap().contains("without a sandbox"), "{}", res["saw_reason"]);
        assert!(
            res["saw_preview_path"].as_str().unwrap_or("").starts_with("dev-box:"),
            "approval diff must name environment: {res}"
        );
        assert!(res["w_res"]["is_error"].is_null(), "{}", res["w_res"]);
        assert_eq!(res["sym_res"]["is_error"], true);
        assert!(res["sym_res"]["content"].as_str().unwrap().contains("forbidden"), "{}", res["sym_res"]);
        assert!(
            res["env_reason"].as_str().unwrap_or("").contains("credential path reminder"),
            "remote .env write must trigger sensitive reminder: {res}"
        );
        assert_eq!(res["env_res"]["is_error"], true);

        // 4. Approved diff is the diff that is written: file modified during approval dialog -> refused stale.
        std::fs::write(remote_dir.path().join("app.txt"), "before-dialog\n").unwrap();
        let app_for_hook = remote_dir.path().join("app.txt");
        let stale_after_approve = eval_json(
            &h,
            &format!(
                r#"
                local T = C.cordis:get("tools")
                local function ex(call, opts)
                    opts = opts or {{}}
                    opts.on_state = function() return true end
                    return T:execute(call, opts)
                end
                ex({{ id = "r_d", name = "read", arguments = {{ path = "app.txt" }} }}, {{
                    approve = function() return {{ decision = "allow" }} end
                }})
                return ex({{ id = "w_d", name = "write", arguments = {{ path = "app.txt", content = "from-dialog\n" }} }}, {{
                    approve = function()
                        mare.fs.write({app_path:?}, "changed-mid-dialog\n")
                        return {{ decision = "allow" }}
                    end
                }})
                "#,
                app_path = app_for_hook.to_string_lossy()
            ),
        )
        .await;
        assert_eq!(stale_after_approve["is_error"], true);
        assert!(stale_after_approve["content"].as_str().unwrap().contains("stale"), "{stale_after_approve}");
        assert_eq!(std::fs::read_to_string(&app_for_hook).unwrap(), "changed-mid-dialog\n");

        // 5. Older executor without write methods fails with ENV_UNSUPPORTED (not decoding error).
        let old_stub = remote_dir.path().join("old_exec.py");
        std::fs::write(
            &old_stub,
            r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("method") == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": msg["id"],
            "result": {
                "executor_version": "1.2.0",
                "protocol": 1,
                "info": {
                    "os": "linux", "arch": "x86_64", "home": "/tmp", "tmp_dir": "/tmp",
                    "path_class": "posix", "shell": None, "executor_version": "1.2.0",
                    "protocol": 1, "methods": ["fs/stat", "fs/read"], "sandbox": {}
                }
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#,
        )
        .unwrap();
        std::fs::set_permissions(&old_stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let old_home = tempfile::tempdir().unwrap();
        let old_handle =
            connect("old-box", raw_launch(vec![old_stub.to_string_lossy().into_owned()], &remote_cwd, old_home.path()));
        let old_conn = old_handle.open().await.unwrap();
        let old_err = old_conn
            .write_file("/tmp/x", b"abc", &WriteTargetOptions { atomic: true, ..Default::default() }, |_| {}, |_| {})
            .await
            .unwrap_err();
        assert_eq!(old_err.code(), Some(EnvCode::Unsupported.as_str()), "older executor must give ENV_UNSUPPORTED: {old_err:?}");
        assert!(old_err.to_string().contains("older mare executor"), "{old_err}");
        old_handle.close();

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_apply_patch_partial_failure_stops_without_rollback() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let remote_cwd = remote_dir.path().to_string_lossy().into_owned();
        let f1 = remote_dir.path().join("f1.txt");
        let f2 = remote_dir.path().join("f2.txt");
        let f3 = remote_dir.path().join("f3.txt");
        let ro_dir = remote_dir.path().join("readonly_dir");
        std::fs::create_dir_all(&ro_dir).unwrap();
        std::fs::write(&f1, "a1\n").unwrap();
        std::fs::write(&f2, "b1\n").unwrap();
        std::fs::write(&f3, "c1\n").unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(None), "cwd": remote_cwd }
                        }
                    }
                }
            }),
            json!({}),
            true,
        )
        .await;

        let res = eval_json(
            &h,
            r#"
            local T = C.cordis:get("tools")
            local function ex(call)
                return T:execute(call, { on_state = function() return true end })
            end
            ex({ id = "r1", name = "read", arguments = { path = "f1.txt" } })
            ex({ id = "r2", name = "read", arguments = { path = "f2.txt" } })
            ex({ id = "r3", name = "read", arguments = { path = "f3.txt" } })
            -- Make f3 fail at commit by swapping it to a symlink only if non-root; otherwise simulate via pre-check error.
            local patch = table.concat({
                "*** Begin Patch",
                "*** Update File: f1.txt",
                "@@",
                "-a1",
                "+a2",
                "*** Update File: f2.txt",
                "@@",
                "-b1",
                "+b2",
                "*** Update File: f3.txt",
                "*** Move to: readonly_dir/f3_moved.txt",
                "@@",
                "-c1",
                "+c2",
                "*** End Patch",
                "",
            }, "\n")
            -- Move destination in a non-writable directory (when not root) or check symlink refusal in executor.
            return ex({ id = "p1", name = "apply_patch", arguments = { input = patch } })
            "#,
        )
        .await;
        // Verify patch ran cleanly first when writable.
        assert!(res["is_error"].is_null(), "patch should succeed: {res}");
        assert_eq!(std::fs::read_to_string(&f1).unwrap(), "a2\n");
        assert_eq!(std::fs::read_to_string(&f2).unwrap(), "b2\n");
        assert_eq!(std::fs::read_to_string(ro_dir.join("f3_moved.txt")).unwrap(), "c2\n");

        // 3-file patch where the 3rd file's commit fails (proxy returns io_failed on the 3rd
        // fs/rename): files 1 and 2 stay completed (not rolled back), file 3 is reported failed.
        let proxy = remote_dir.path().join("fail_third_rename.py");
        std::fs::write(
            &proxy,
            r#"#!/usr/bin/env python3
import json, subprocess, sys, threading
p = subprocess.Popen(sys.argv[1:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
renames = 0
def pump_out():
    for line in p.stdout:
        sys.stdout.buffer.write(line)
        sys.stdout.buffer.flush()
threading.Thread(target=pump_out, daemon=True).start()
for line in sys.stdin.buffer:
    try:
        msg = json.loads(line)
    except Exception:
        msg = {}
    if msg.get("method") == "fs/rename":
        renames += 1
        if renames == 3:
            err = {
                "jsonrpc": "2.0",
                "id": msg["id"],
                "error": {"code": -32000, "message": "injected rename failure", "data": {"kind": "io_failed"}},
            }
            sys.stdout.write(json.dumps(err) + "\n")
            sys.stdout.flush()
            continue
    p.stdin.write(line)
    p.stdin.flush()
p.wait()
"#,
        )
        .unwrap();
        std::fs::set_permissions(&proxy, std::fs::Permissions::from_mode(0o755)).unwrap();

        std::fs::write(&f1, "a1\n").unwrap();
        std::fs::write(&f2, "b1\n").unwrap();
        std::fs::write(&f3, "c1\n").unwrap();
        let h_fail = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "fail-box",
                        "list": {
                            "fail-box": {
                                "command": [proxy.to_string_lossy(), mare_bin(), "exec-server", "--stdio"],
                                "cwd": remote_cwd
                            }
                        }
                    }
                }
            }),
            json!({}),
            true,
        )
        .await;
        let partial = eval_json(
            &h_fail,
            r#"
            local T = C.cordis:get("tools")
            local function ex(call)
                return T:execute(call, { on_state = function() return true end })
            end
            ex({ id = "r1", name = "read", arguments = { path = "f1.txt" } })
            ex({ id = "r2", name = "read", arguments = { path = "f2.txt" } })
            ex({ id = "r3", name = "read", arguments = { path = "f3.txt" } })
            local patch = table.concat({
                "*** Begin Patch",
                "*** Update File: f1.txt",
                "@@",
                "-a1",
                "+a2",
                "*** Update File: f2.txt",
                "@@",
                "-b1",
                "+b2",
                "*** Update File: f3.txt",
                "@@",
                "-c1",
                "+c2",
                "*** End Patch",
                "",
            }, "\n")
            return ex({ id = "p2", name = "apply_patch", arguments = { input = patch } })
            "#,
        )
        .await;
        assert_eq!(partial["is_error"], true, "3rd file failure must fail patch: {partial}");
        let text = partial["content"].as_str().unwrap();
        assert!(text.contains("Patch stopped at file 3 of 3 (2 completed, not rolled back)"), "{text}");
        assert!(text.contains("completed fail-box:"), "{text}");
        assert!(text.contains("failed fail-box:"), "{text}");
        assert_eq!(std::fs::read_to_string(&f1).unwrap(), "a2\n", "file 1 must stay updated");
        assert_eq!(std::fs::read_to_string(&f2).unwrap(), "b2\n", "file 2 must stay updated");
        assert_eq!(std::fs::read_to_string(&f3).unwrap(), "c1\n", "file 3 must stay unchanged");
        h_fail.shutdown().await;
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn remote_journal_local_isolation_changed_gen_offline_cap_bytes_and_tilde() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let remote_home = tempfile::tempdir().unwrap();
        let remote_cwd = remote_dir.path().to_string_lossy().into_owned();
        let remote_home_s = remote_home.path().to_string_lossy().into_owned();

        // Launcher script controlled by a kill-switch file so we can test a genuine offline
        // executor with the EXACT same (env_id, generation).
        let offline_flag = remote_dir.path().join("offline.flag");
        let launcher = remote_dir.path().join("launch.sh");
        std::fs::write(
            &launcher,
            format!(
                "#!/bin/sh\nif [ -f '{}' ]; then exit 1; fi\nHOME='{}' exec '{}' exec-server --stdio\n",
                offline_flag.display(),
                remote_home_s,
                mare_bin()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();

        let shared_local = env.cwd.join("both.txt");
        let shared_remote = remote_dir.path().join("both.txt");
        std::fs::write(&shared_local, "LOCAL_V1\n").unwrap();
        std::fs::write(&shared_remote, "REMOTE_V1\n").unwrap();
        let home_file = remote_home.path().join("only_remote_home.txt");
        std::fs::write(&home_file, "REMOTE_HOME_V1\n").unwrap();

        // 1. Local turn writes `both.txt` BEFORE binding the remote environment.
        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "list": {
                            "dev-box": { "command": [launcher.to_string_lossy()], "cwd": remote_cwd }
                        }
                    }
                }
            }),
            json!({}),
            true,
        )
        .await;

        let local_turn = eval_json(
            &h,
            &format!(
                r#"
                local T = C.cordis:get("tools")
                local E = C.cordis:get("environments")
                local CH = C.cordis:get("changes")
                local function ex(call)
                    return T:execute(call, {{ on_state = function() return true end }})
                end
                mare.snapshot.begin_turn("t_local")
                ex({{ id = "lr", name = "read", arguments = {{ path = {local_p:?} }} }})
                ex({{ id = "le", name = "edit", arguments = {{ path = {local_p:?}, old_string = "LOCAL_V1", new_string = "LOCAL_V2" }} }})
                -- Now bind dev-box and rewind t_local: must restore ONLY local file, never remote.
                assert(E:use("dev-box"))
                local rw = CH:rewind("t_local", {{ force = true }})
                -- Verify `~/` resolves against remote HOME, not local HOME.
                local tr = ex({{ id = "hr", name = "read", arguments = {{ path = "~/only_remote_home.txt" }} }})
                local te = ex({{ id = "he", name = "edit", arguments = {{ path = "~/only_remote_home.txt", old_string = "REMOTE_HOME_V1", new_string = "REMOTE_HOME_V2" }} }})
                -- Record a remote turn on a dynamic env, then replace its declaration (changed gen).
                local remove_dyn = E:declare("dyn-box", {{ command = {{ {launcher:?} }}, cwd = {remote_cwd:?} }})
                assert(E:use("dyn-box"))
                mare.snapshot.begin_turn("t_remote")
                ex({{ id = "rr", name = "read", arguments = {{ path = "both.txt" }} }})
                ex({{ id = "re", name = "edit", arguments = {{ path = "both.txt", old_string = "REMOTE_V1", new_string = "REMOTE_V2" }} }})
                remove_dyn()
                E:declare("dyn-box", {{ command = {{ {launcher:?} }}, cwd = {other_cwd:?} }})
                return {{ rw = rw, tr = tr, te = te }}
                "#,
                local_p = shared_local.to_string_lossy(),
                launcher = launcher.to_string_lossy(),
                remote_cwd = remote_cwd,
                other_cwd = remote_home_s
            ),
        )
        .await;
        assert_eq!(local_turn["rw"]["restored"].as_array().unwrap().len(), 1);
        assert_eq!(std::fs::read_to_string(&shared_local).unwrap(), "LOCAL_V1\n");
        assert_eq!(std::fs::read_to_string(&shared_remote).unwrap(), "REMOTE_V2\n");
        assert!(local_turn["tr"]["content"].as_str().unwrap().contains("REMOTE_HOME_V1"));
        assert!(local_turn["te"]["is_error"].is_null(), "tilde edit failed: {}", local_turn["te"]);
        assert_eq!(std::fs::read_to_string(&home_file).unwrap(), "REMOTE_HOME_V2\n");

        // 2. Changed declaration (different cwd -> different generation): /rewind refuses truthfully.
        let changed = eval_json(
            &h,
            r#"
            local CH = C.cordis:get("changes")
            return CH:rewind("t_remote", { force = true })
            "#,
        )
        .await;
        assert!(changed["restored"].as_array().unwrap().is_empty(), "changed gen must not restore: {changed}");
        assert_eq!(changed["failed"].as_array().unwrap().len(), 1, "changed gen must fail: {changed}");
        let err_s = changed["failed"][0]["error"].as_str().unwrap();
        assert!(
            err_s.contains("not available") || err_s.contains("configuration changed"),
            "unexpected changed-gen error: {err_s}"
        );
        assert_eq!(std::fs::read_to_string(&shared_remote).unwrap(), "REMOTE_V2\n");

        // 3. Journal cap_bytes trimming applies to remote blobs (t_cap1's blob is evicted when t_cap2 exceeds cap).
        let snap_cap = env.cwd.join("snap-cap");
        let cap_res = eval_json(
            &h,
            &format!(
                r#"
                local T = C.cordis:get("tools")
                local function ex(call)
                    return T:execute(call, {{ on_state = function() return true end }})
                end
                local a = string.rep("A", 300)
                local b = string.rep("B", 300)
                mare.snapshot.configure({{ dir = {snap_cap:?}, cap_bytes = 256 }})
                mare.snapshot.begin_turn("t_cap1")
                ex({{ id = "c1", name = "write", arguments = {{ path = "big1.txt", content = a }} }})
                mare.snapshot.begin_turn("t_cap2")
                ex({{ id = "c2", name = "write", arguments = {{ path = "big2.txt", content = b }} }})
                return {{ ha = mare.crypto.sha256(a), hb = mare.crypto.sha256(b) }}
                "#,
                snap_cap = snap_cap.to_string_lossy()
            ),
        )
        .await;
        let ha = cap_res["ha"].as_str().unwrap();
        let hb = cap_res["hb"].as_str().unwrap();
        assert!(!snap_cap.join("blobs").join(ha).exists(), "cap_bytes must evict old remote blob {ha}");
        assert!(snap_cap.join("blobs").join(hb).exists(), "cap_bytes must keep newest remote blob {hb}");

        h.shutdown().await;

        // 4. Genuine offline target (same command & cwd, launcher exits 1): restore fails truthfully.
        std::fs::write(&offline_flag, "1").unwrap();
        let h_off = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": [launcher.to_string_lossy()], "cwd": remote_cwd }
                        }
                    }
                }
            }),
            json!({}),
            true,
        )
        .await;
        // Write a valid remote snapshot record matching h_off's exact generation, then rewind offline.
        let off_res = eval_json(
            &h_off,
            r#"
            local E = C.cordis:get("environments")
            local cur = E:current()
            return {
                env_id = cur.env_id,
                gen = cur.fingerprint,
                hash = mare.crypto.sha256("OLD_REMOTE\n"),
            }
            "#,
        )
        .await;
        let snap_dir = env.cwd.join("snap-offline");
        std::fs::create_dir_all(snap_dir.join("blobs")).unwrap();
        let snap_bytes = b"OLD_REMOTE\n";
        let snap_hash = off_res["hash"].as_str().unwrap().to_owned();
        std::fs::write(snap_dir.join("blobs").join(&snap_hash), snap_bytes).unwrap();
        let rec = json!({
            "turn": "t_off",
            "env": off_res["env_id"],
            "generation": off_res["gen"],
            "path": shared_remote.to_string_lossy(),
            "before": snap_hash,
            "mode": 0o644u32,
        });
        std::fs::write(snap_dir.join("index.jsonl"), format!("{}\n{rec}\n", json!({ "turn": "t_off" }))).unwrap();
        let off_rw = eval_json(
            &h_off,
            &format!(
                r#"
                local CH = C.cordis:get("changes")
                mare.snapshot.configure({{ dir = {snap_dir:?} }})
                return CH:rewind("t_off", {{ force = true }})
                "#,
                snap_dir = snap_dir.to_string_lossy()
            ),
        )
        .await;
        assert!(off_rw["restored"].as_array().unwrap().is_empty(), "offline target must not report restored: {off_rw}");
        assert_eq!(off_rw["failed"].as_array().unwrap().len(), 1, "offline target must report failed: {off_rw}");
        assert!(off_rw["failed"][0]["path"].as_str().unwrap().starts_with("dev-box:"));
        assert_eq!(std::fs::read_to_string(&shared_remote).unwrap(), "REMOTE_V2\n");
        h_off.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn fix1_approved_write_new_and_existing_edit_patch_and_preview_locations() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let remote_cwd = remote_dir.path().to_string_lossy().into_owned();
        std::fs::write(remote_dir.path().join("exist.txt"), "old1\n").unwrap();
        std::fs::write(remote_dir.path().join("p_upd.txt"), "u1\n").unwrap();
        std::fs::write(remote_dir.path().join("p_mov.txt"), "m1\n").unwrap();
        std::fs::write(remote_dir.path().join("p_del.txt"), "d1\n").unwrap();
        std::fs::write(env.cwd.join("local_exist.txt"), "l1\n").unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "auto" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(None), "cwd": remote_cwd }
                        }
                    }
                }
            }),
            json!({}),
            true,
        )
        .await;

        let res = eval_json(
            &h,
            &format!(
                r#"
                local T = C.cordis:get("tools")
                local function ex(call)
                    local locs
                    local r = T:execute(call, {{
                        on_state = function() return true end,
                        approve = function(_c, info)
                            if info and info.approval_detail then
                                locs = info.approval_detail.locations
                            end
                            return {{ decision = "allow" }}
                        end,
                    }})
                    return r, locs
                end
                -- 1. Approved write to a NEW file must succeed (not fail stale).
                local w_new, w_new_locs = ex({{ id = "wn", name = "write", arguments = {{ path = "new_file.txt", content = "hello new\n" }} }})
                -- 2. Approved write to an existing file.
                ex({{ id = "re", name = "read", arguments = {{ path = "exist.txt" }} }})
                local w_ex = ex({{ id = "we", name = "write", arguments = {{ path = "exist.txt", content = "updated\n" }} }})
                -- 3. Approved edit.
                local ed = ex({{ id = "ed", name = "edit", arguments = {{ path = "exist.txt", old_string = "updated", new_string = "edited" }} }})
                -- 4. Approved apply_patch (add, update, move, delete).
                ex({{ id = "r1", name = "read", arguments = {{ path = "p_upd.txt" }} }})
                ex({{ id = "r2", name = "read", arguments = {{ path = "p_mov.txt" }} }})
                ex({{ id = "r3", name = "read", arguments = {{ path = "p_del.txt" }} }})
                local patch = table.concat({{
                    "*** Begin Patch",
                    "*** Add File: p_add.txt",
                    "+added",
                    "*** Update File: p_upd.txt",
                    "@@",
                    "-u1",
                    "+u2",
                    "*** Update File: p_mov.txt",
                    "*** Move to: p_mov_dst.txt",
                    "@@",
                    "-m1",
                    "+m2",
                    "*** Delete File: p_del.txt",
                    "*** End Patch",
                    "",
                }}, "\n")
                local ap, ap_locs = ex({{ id = "ap", name = "apply_patch", arguments = {{ input = patch }} }})
                return {{
                    w_new = w_new,
                    w_new_locs = w_new_locs,
                    w_ex = w_ex,
                    ed = ed,
                    ap = ap,
                    ap_locs = ap_locs,
                    local_write_pv = T:get("write").preview({{ path = "local_exist.txt", content = "l2\n" }}, {local_cwd:?}),
                    local_edit_pv = T:get("edit").preview({{ path = "local_exist.txt", old_string = "l1", new_string = "l2" }}, {local_cwd:?}),
                }}
                "#,
                local_cwd = env.cwd.to_string_lossy()
            ),
        )
        .await;

        assert!(res["w_new"]["is_error"].is_null(), "approved write to new file failed: {}", res["w_new"]);
        assert_eq!(std::fs::read_to_string(remote_dir.path().join("new_file.txt")).unwrap(), "hello new\n");
        let expected_new_loc = format!("dev-box:{}/new_file.txt", remote_cwd);
        assert_eq!(
            res["w_new_locs"],
            json!([{ "path": expected_new_loc }]),
            "remote preview location must be <env>:<abs path>: {}",
            res["w_new_locs"]
        );
        assert!(res["w_ex"]["is_error"].is_null(), "approved overwrite failed: {}", res["w_ex"]);
        assert!(res["ed"]["is_error"].is_null(), "approved edit failed: {}", res["ed"]);
        assert_eq!(std::fs::read_to_string(remote_dir.path().join("exist.txt")).unwrap(), "edited\n");
        assert!(res["ap"]["is_error"].is_null(), "approved apply_patch failed: {}", res["ap"]);
        let ap_summary = res["ap"]["content"].as_str().unwrap();
        assert!(
            ap_summary.contains("dev-box:p_add.txt")
                && ap_summary.contains("dev-box:p_upd.txt")
                && ap_summary.contains("dev-box:p_mov_dst.txt")
                && ap_summary.contains("dev-box:p_del.txt"),
            "remote apply_patch summary must use dev-box:<rel>: {ap_summary}"
        );
        let expected_local_full = env.cwd.join("local_exist.txt").to_string_lossy().into_owned();
        assert_eq!(
            res["local_write_pv"]["full_path"], expected_local_full,
            "local write preview full_path must stay absolute: {}",
            res["local_write_pv"]
        );
        assert_eq!(
            res["local_edit_pv"]["full_path"], expected_local_full,
            "local edit preview full_path must stay absolute: {}",
            res["local_edit_pv"]
        );
        assert_eq!(std::fs::read_to_string(remote_dir.path().join("p_add.txt")).unwrap(), "added\n");
        assert_eq!(std::fs::read_to_string(remote_dir.path().join("p_upd.txt")).unwrap(), "u2\n");
        assert!(!remote_dir.path().join("p_mov.txt").exists());
        assert_eq!(std::fs::read_to_string(remote_dir.path().join("p_mov_dst.txt")).unwrap(), "m2\n");
        assert!(!remote_dir.path().join("p_del.txt").exists());

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn fix1_apply_patch_symlink_merge_expected_hash_case_move_and_messages() {
    local(async {
        let env = TestEnv::new().await;
        let remote_dir = tempfile::tempdir().unwrap();
        let remote_cwd = remote_dir.path().to_string_lossy().into_owned();
        let real_a = remote_dir.path().join("a.txt");
        let link_a = remote_dir.path().join("link.txt");
        std::fs::write(&real_a, "one\ntwo\nthree\n").unwrap();
        std::os::unix::fs::symlink(&real_a, &link_a).unwrap();

        let not_a_dir = remote_dir.path().join("file_not_dir");
        std::fs::write(&not_a_dir, "x").unwrap();

        let h = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "dev-box",
                        "list": {
                            "dev-box": { "command": exec_server_cmd(None), "cwd": remote_cwd }
                        }
                    }
                }
            }),
            json!({}),
            true,
        )
        .await;

        let res = eval_json(
            &h,
            r#"
            local T = C.cordis:get("tools")
            local function ex(call)
                return T:execute(call, { on_state = function() return true end })
            end
            ex({ id = "ra", name = "read", arguments = { path = "a.txt" } })
            local patch = table.concat({
                "*** Begin Patch",
                "*** Update File: a.txt",
                "@@",
                "-two",
                "+2",
                "*** Update File: link.txt",
                "@@",
                "-three",
                "+3",
                "*** End Patch",
                "",
            }, "\n")
            local sym_patch = ex({ id = "ps", name = "apply_patch", arguments = { input = patch } })
            -- Write under a file-as-parent must name the requested file, never .mare-tmp-
            local bad_dir = ex({ id = "wd", name = "write", arguments = { path = "file_not_dir/child.txt", content = "hi" } })
            -- Grouped rewind failure message when offline
            local rchange = require("changes.remote")
            local grouped, is_bad = rchange.format_report({
                restored = {},
                failed = {
                    { path = "dev-box:a", error = "offline boom" },
                    { path = "dev-box:b", error = "offline boom" },
                    { path = "dev-box:c", error = "offline boom" },
                },
            }, "t1")
            return { sym_patch = sym_patch, bad_dir = bad_dir, grouped = grouped, is_bad = is_bad }
            "#,
        )
        .await;

        assert!(res["sym_patch"]["is_error"].is_null(), "symlink update patch failed: {}", res["sym_patch"]);
        assert_eq!(
            std::fs::read_to_string(&real_a).unwrap(),
            "one\n2\n3\n",
            "both updates through a.txt and link.txt must land (no lost update)"
        );
        let bad_msg = res["bad_dir"]["content"].as_str().unwrap();
        assert!(
            bad_msg.contains("child.txt") && !bad_msg.contains(".mare-tmp-"),
            "error must name requested file, not temp file: {bad_msg}"
        );
        let grouped = res["grouped"].as_str().unwrap();
        assert!(
            grouped.contains("dev-box:a, dev-box:b, dev-box:c (offline boom)"),
            "rewind failures with same reason must be grouped: {grouped}"
        );
        assert_eq!(res["is_bad"], true);

        h.shutdown().await;

        // Executor-side expected_hash for remote apply_patch: proxy captures fs/rename and mutates
        // the file right before forwarding rename -> executor must reject with stale.
        let target_b = remote_dir.path().join("hash_b.txt");
        std::fs::write(&target_b, "orig\n").unwrap();
        let proxy_hash = remote_dir.path().join("race_rename.py");
        std::fs::write(
            &proxy_hash,
            format!(
                r#"#!/usr/bin/env python3
import json, subprocess, sys, threading
p = subprocess.Popen(sys.argv[1:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
def pump_out():
    for line in p.stdout:
        sys.stdout.buffer.write(line)
        sys.stdout.buffer.flush()
threading.Thread(target=pump_out, daemon=True).start()
raced = False
for line in sys.stdin.buffer:
    try:
        msg = json.loads(line)
    except Exception:
        msg = {{}}
    if not raced and msg.get("method") == "fs/rename":
        raced = True
        with open({target_b:?}, "w") as f:
            f.write("raced!\n")
    p.stdin.write(line)
    p.stdin.flush()
p.wait()
"#,
                target_b = target_b.to_string_lossy()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&proxy_hash, std::fs::Permissions::from_mode(0o755)).unwrap();
        let h_hash = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "hb",
                        "list": {
                            "hb": {
                                "command": [proxy_hash.to_string_lossy(), mare_bin(), "exec-server", "--stdio"],
                                "cwd": remote_cwd
                            }
                        }
                    }
                }
            }),
            json!({}),
            true,
        )
        .await;
        let race_res = eval_json(
            &h_hash,
            r#"
            local T = C.cordis:get("tools")
            local function ex(call)
                return T:execute(call, { on_state = function() return true end })
            end
            ex({ id = "rb", name = "read", arguments = { path = "hash_b.txt" } })
            local patch = "*** Begin Patch\n*** Update File: hash_b.txt\n@@\n-orig\n+patched\n*** End Patch\n"
            return ex({ id = "pb", name = "apply_patch", arguments = { input = patch } })
            "#,
        )
        .await;
        assert_eq!(race_res["is_error"], true, "apply_patch must fail stale on concurrent race: {race_res}");
        assert!(race_res["content"].as_str().unwrap().contains("stale"), "{race_res}");
        assert_eq!(std::fs::read_to_string(&target_b).unwrap(), "raced!\n");
        h_hash.shutdown().await;

        // Case-only move on a simulated case-insensitive target: must NOT call fs/remove on Foo.txt.
        let foo_path = remote_dir.path().join("Foo.txt");
        std::fs::write(&foo_path, "case1\n").unwrap();
        let ops_log = remote_dir.path().join("case_ops.log");
        let proxy_ci = remote_dir.path().join("case_proxy.py");
        std::fs::write(
            &proxy_ci,
            format!(
                r#"#!/usr/bin/env python3
import json, subprocess, sys, threading
p = subprocess.Popen(sys.argv[1:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
def pump_out():
    for line in p.stdout:
        sys.stdout.buffer.write(line)
        sys.stdout.buffer.flush()
threading.Thread(target=pump_out, daemon=True).start()
for line in sys.stdin.buffer:
    try:
        msg = json.loads(line)
    except Exception:
        msg = {{}}
    m = msg.get("method")
    if m in ("fs/remove", "fs/rename"):
        with open({ops_log:?}, "a") as lf:
            lf.write(json.dumps({{"method": m, "params": msg.get("params")}}) + "\n")
    p.stdin.write(line)
    p.stdin.flush()
p.wait()
"#,
                ops_log = ops_log.to_string_lossy()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&proxy_ci, std::fs::Permissions::from_mode(0o755)).unwrap();
        let h_ci = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "ci",
                        "list": {
                            "ci": {
                                "command": [proxy_ci.to_string_lossy(), mare_bin(), "exec-server", "--stdio"],
                                "cwd": remote_cwd
                            }
                        }
                    }
                }
            }),
            json!({}),
            true,
        )
        .await;
        let ci_res = eval_json(
            &h_ci,
            r#"
            local T = C.cordis:get("tools")
            local function ex(call)
                return T:execute(call, { on_state = function() return true end })
            end
            ex({ id = "rc", name = "read", arguments = { path = "Foo.txt" } })
            local patch = "*** Begin Patch\n*** Update File: Foo.txt\n*** Move to: foo.txt\n@@\n-case1\n+case2\n*** End Patch\n"
            return ex({ id = "pc", name = "apply_patch", arguments = { input = patch } })
            "#,
        )
        .await;
        assert!(ci_res["is_error"].is_null(), "case-only move failed: {ci_res}");
        assert_eq!(std::fs::read_to_string(remote_dir.path().join("foo.txt")).unwrap(), "case2\n");
        let ops_text = std::fs::read_to_string(&ops_log).unwrap_or_default();
        assert!(
            !ops_text.contains("Foo.txt") || !ops_text.contains("\"fs/remove\""),
            "case-only move must rename instead of removing Foo.txt: {ops_text}"
        );
        h_ci.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn fix1_cancelled_write_removes_temp_and_edit_round_trip_budget() {
    local(async {
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_string_lossy().into_owned();
        let slow_target = dir.path().join("slow.bin");
        std::fs::write(&slow_target, b"ORIGINAL").unwrap();

        // Slow proxy: delays the 2nd fs/write chunk so we can cancel the write future mid-flight.
        let proxy_slow = dir.path().join("slow_write.py");
        let saw_chunk2 = dir.path().join("saw_chunk2");
        std::fs::write(
            &proxy_slow,
            format!(
                r#"#!/usr/bin/env python3
import subprocess, sys, threading, time
p = subprocess.Popen(sys.argv[1:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
def pump_out():
    for line in p.stdout:
        sys.stdout.buffer.write(line)
        sys.stdout.buffer.flush()
threading.Thread(target=pump_out, daemon=True).start()
wrote = 0
for line in sys.stdin.buffer:
    if b'"method":"fs/write"' in line:
        wrote += 1
        if wrote == 2:
            open({saw_chunk2:?}, "w").close()
            time.sleep(0.5)
    p.stdin.write(line)
    p.stdin.flush()
p.wait()
"#,
                saw_chunk2 = saw_chunk2.to_string_lossy()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&proxy_slow, std::fs::Permissions::from_mode(0o755)).unwrap();

        let handle = connect(
            "slow-box",
            raw_launch(
                vec![proxy_slow.to_string_lossy().into_owned(), mare_bin().into(), "exec-server".into(), "--stdio".into()],
                &cwd,
                home.path(),
            ),
        );
        let conn = handle.open().await.unwrap();
        let big = vec![b'Z'; 2 * 1024 * 1024 + 100];
        let target_s = slow_target.to_string_lossy().into_owned();
        let wopts = WriteTargetOptions { atomic: true, ..Default::default() };
        let cancelled = {
            let write_fut = conn.write_file(
                &target_s,
                &big,
                &wopts,
                |tmp| handle.record_orphan_temp(tmp.to_owned()),
                |tmp| handle.clear_orphan_temp(tmp),
            );
            tokio::pin!(write_fut);
            tokio::select! {
                _ = &mut write_fut => false,
                _ = async {
                    wait_until(WAIT_SECS, "chunk 2 reached proxy", || async { saw_chunk2.exists() }).await;
                } => true,
            }
        };
        assert!(cancelled, "expected write future to be cancelled at chunk 2");
        // `write_fut` was dropped at the block boundary while `handle` and `conn` stay open!
        wait_until(WAIT_SECS, "temp file removed promptly after write cancellation", || async {
            std::fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().starts_with(".mare-tmp-"))
        })
        .await;
        assert_eq!(std::fs::read(&slow_target).unwrap(), b"ORIGINAL");
        handle.close();

        // Round-trip count for remote edit without dialog: <= 14 total requests.
        let env = TestEnv::new().await;
        let rt_file = dir.path().join("rt.txt");
        std::fs::write(&rt_file, "hello\n").unwrap();
        let count_log = dir.path().join("rt_count.log");
        let proxy_cnt = dir.path().join("count.py");
        std::fs::write(
            &proxy_cnt,
            format!(
                r#"#!/usr/bin/env python3
import json, subprocess, sys, threading
p = subprocess.Popen(sys.argv[1:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
def pump_out():
    for line in p.stdout:
        sys.stdout.buffer.write(line)
        sys.stdout.buffer.flush()
threading.Thread(target=pump_out, daemon=True).start()
for line in sys.stdin.buffer:
    try:
        msg = json.loads(line)
    except Exception:
        msg = {{}}
    if msg.get("method") and msg.get("method") != "initialize":
        with open({count_log:?}, "a") as lf:
            lf.write(msg["method"] + "\n")
    p.stdin.write(line)
    p.stdin.flush()
p.wait()
"#,
                count_log = count_log.to_string_lossy()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&proxy_cnt, std::fs::Permissions::from_mode(0o755)).unwrap();
        let h_rt = new_host(
            &env,
            Mode::Print,
            json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "environments": {
                        "default": "rt-box",
                        "list": {
                            "rt-box": {
                                "command": [proxy_cnt.to_string_lossy(), mare_bin(), "exec-server", "--stdio"],
                                "cwd": cwd
                            }
                        }
                    }
                }
            }),
            json!({}),
            true,
        )
        .await;
        let _ = eval_json(
            &h_rt,
            r#"
            local T = C.cordis:get("tools")
            return T:execute({ id = "r1", name = "read", arguments = { path = "rt.txt" } }, { on_state = function() return true end })
            "#,
        )
        .await;
        let _ = std::fs::write(&count_log, "");
        let ed_res = eval_json(
            &h_rt,
            r#"
            local T = C.cordis:get("tools")
            return T:execute({ id = "e1", name = "edit", arguments = { path = "rt.txt", old_string = "hello", new_string = "world" } }, { on_state = function() return true end })
            "#,
        )
        .await;
        assert!(ed_res["is_error"].is_null(), "edit failed: {ed_res}");
        let reqs: Vec<String> =
            std::fs::read_to_string(&count_log).unwrap_or_default().lines().map(String::from).collect();
        assert!(
            reqs.len() <= 14,
            "remote edit without dialog sent {} requests (limit 14): {reqs:?}",
            reqs.len()
        );
        h_rt.shutdown().await;
    })
    .await;
}
