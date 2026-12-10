//! End-to-end tests for `mare update [--self|--plugins|--all] [-y] [--method <m>]`.

#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::process::Command;

use serde_json::json;

use crate::common::*;

fn init_git_repo(dir: &std::path::Path, plugin_name: &str, tag: &str) {
    let pdir = dir.join("plugins").join(plugin_name);
    std::fs::create_dir_all(&pdir).unwrap();
    std::fs::write(pdir.join("init.lua"), format!("return {{ name = {plugin_name:?}, apply = function() end }}\n"))
        .unwrap();
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec!["config", "user.name", "Test"],
        vec!["config", "user.email", "test@example.com"],
        vec!["add", "-A"],
        vec!["commit", "-q", "-m", "init"],
        vec!["tag", tag],
    ] {
        let out = fixture_git(dir).args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
}

fn commit_tag(dir: &std::path::Path, tag: &str, msg: &str) {
    std::fs::write(dir.join("VERSION"), format!("{tag}\n")).unwrap();
    for args in [
        vec!["config", "user.name", "Test"],
        vec!["config", "user.email", "test@example.com"],
        vec!["add", "-A"],
        vec!["commit", "-q", "-m", msg],
        vec!["tag", tag],
    ] {
        let out = fixture_git(dir).args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn mare_update_managed_method_runs_channel_command_after_yes_without_mutating_binary() {
    use std::os::unix::fs::PermissionsExt;

    local(async {
        let env = TestEnv::new().await;
        let fake_bin = tempfile::tempdir().unwrap();
        let invoked_log = fake_bin.path().join("invoked.txt");
        let brew_script = fake_bin.path().join("brew");
        std::fs::write(&brew_script, format!("#!/bin/sh\necho \"$@\" > {}\nexit 0\n", invoked_log.display())).unwrap();
        std::fs::set_permissions(&brew_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let orig_path = std::env::var("PATH").unwrap_or_default();
        let test_path = format!("{}:{orig_path}", fake_bin.path().display());

        // Non-interactive without -y must refuse before running `brew`
        let refused = run_output(
            mare_cmd()
                .env("MARE_HOME", env.home.path())
                .env("PATH", &test_path)
                .args(["update", "--self", "--method", "brew", "--json"]),
        );
        assert!(!refused.status.success(), "expected refusal without -y");
        assert!(!invoked_log.exists(), "brew must not run without -y");

        // With -y, invokes `brew upgrade mare` cleanly
        let ok = run_output(
            mare_cmd()
                .env("MARE_HOME", env.home.path())
                .env("PATH", &test_path)
                .args(["update", "--self", "--method", "brew", "-y", "--json"]),
        );
        assert!(ok.status.success(), "stderr: {}", String::from_utf8_lossy(&ok.stderr));
        let recorded = std::fs::read_to_string(&invoked_log).unwrap();
        assert_eq!(recorded.trim(), "upgrade mare");
        let report: serde_json::Value = serde_json::from_slice(&ok.stdout).unwrap();
        assert_eq!(report["self_update"]["channel"], "brew");
        assert_eq!(report["self_update"]["status"], "updated");
    })
    .await
}

#[tokio::test]
async fn mare_update_other_channel_prints_manual_and_offline_aborts() {
    local(async {
        let env = TestEnv::new().await;
        let manual = run_output(
            mare_cmd().env("MARE_HOME", env.home.path()).args(["update", "--self", "--method", "other", "--json"]),
        );
        assert!(manual.status.success(), "stderr: {}", String::from_utf8_lossy(&manual.stderr));
        let report: serde_json::Value = serde_json::from_slice(&manual.stdout).unwrap();
        assert_eq!(report["self_update"]["channel"], "other");
        assert_eq!(report["self_update"]["status"], "manual");

        let offline = run_output(
            mare_cmd().env("MARE_HOME", env.home.path()).env("MARE_OFFLINE", "1").args(["update", "--self"]),
        );
        assert!(!offline.status.success());
        assert!(String::from_utf8_lossy(&offline.stderr).contains("MARE_OFFLINE"));
    })
    .await
}

#[cfg(all(unix, target_os = "linux"))]
#[tokio::test]
async fn mare_update_standalone_picks_musl_archive_from_independent_manifest_and_stages() {
    local(async {
        let env = TestEnv::new().await;
        let mock = MockServer::start().await;
        let fake_bin_bytes = b"#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"mare 99.0.0\"; exit 0; fi\n";

        // Independent release manifest fixture mirroring `.github/workflows/release.yaml` (musl on Linux).
        // Do NOT derive expected archive names from production release-target logic.
        let x86_archive_name = "mare-v99.0.0-x86_64-unknown-linux-musl.tar.gz";
        let arm_archive_name = "mare-v99.0.0-aarch64-unknown-linux-musl.tar.gz";
        let x86_archive = mare_shared::lua::test_support::tar_gz(
            "mare-v99.0.0-x86_64-unknown-linux-musl/mare",
            fake_bin_bytes,
        );
        let arm_archive = mare_shared::lua::test_support::tar_gz(
            "mare-v99.0.0-aarch64-unknown-linux-musl/mare",
            fake_bin_bytes,
        );
        let x86_sha = mare_binding::update::sha256_hex(&x86_archive);
        let arm_sha = mare_binding::update::sha256_hex(&arm_archive);
        let checksums = format!(
            "{x86_sha}  {x86_archive_name}\n{arm_sha}  {arm_archive_name}\n{}",
            "b".repeat(64) + "  mare-v99.0.0-aarch64-apple-darwin.tar.gz\n"
        );

        let x86_path = format!("/download/v99.0.0/{x86_archive_name}");
        let arm_path = format!("/download/v99.0.0/{arm_archive_name}");
        mock.route(
            "/releases/latest",
            vec![Resp::status(
                200,
                json!({
                    "tag_name": "v99.0.0",
                    "assets": [
                        { "name": x86_archive_name, "browser_download_url": format!("{}{x86_path}", mock.base) },
                        { "name": arm_archive_name, "browser_download_url": format!("{}{arm_path}", mock.base) },
                        { "name": "checksums.txt", "browser_download_url": format!("{}/download/v99.0.0/checksums.txt", mock.base) }
                    ]
                })
                .to_string(),
            )],
        );
        mock.route("/download/v99.0.0/checksums.txt", vec![Resp::status(200, checksums)]);
        let mut r_x86 = Resp::status(200, "");
        r_x86.raw = Some(x86_archive);
        mock.route(&x86_path, vec![r_x86]);
        let mut r_arm = Resp::status(200, "");
        r_arm.raw = Some(arm_archive);
        mock.route(&arm_path, vec![r_arm]);

        let url = format!("{}/releases/latest", mock.base);
        let home_path = env.home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            run_output(
                mare_cmd()
                    .env("MARE_HOME", &home_path)
                    .env("MARE_UPDATE_URL", &url)
                    .args(["update", "--self", "--method", "standalone", "-y", "--json"]),
            )
        })
        .await
        .unwrap();
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["self_update"]["channel"], "standalone");
        assert_eq!(report["self_update"]["status"], "staged");
        assert_eq!(report["self_update"]["latest_version"], "99.0.0");

        let staged_file = mare_binding::update::staging_dir_for_base(
            &env.home.path().join("state").join("update-staging"),
            std::path::Path::new(mare_bin()),
        )
        .join("staged.json");
        assert!(staged_file.is_file(), "staged.json must exist at {}", staged_file.display());

        // Second distinct install sharing the same MARE_HOME stages into its own slot without clobbering.
        let other_dir = tempfile::tempdir().unwrap();
        let other_exe = other_dir.path().join("mare");
        std::fs::copy(mare_bin(), &other_exe).unwrap();
        let mock2 = MockServer::start().await;
        let fake_bin2 = b"#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"mare 99.1.0\"; exit 0; fi\n";
        let x86_name2 = "mare-v99.1.0-x86_64-unknown-linux-musl.tar.gz";
        let arm_name2 = "mare-v99.1.0-aarch64-unknown-linux-musl.tar.gz";
        let x86_arch2 = mare_shared::lua::test_support::tar_gz("mare-v99.1.0-x86_64-unknown-linux-musl/mare", fake_bin2);
        let arm_arch2 = mare_shared::lua::test_support::tar_gz("mare-v99.1.0-aarch64-unknown-linux-musl/mare", fake_bin2);
        let checksums2 = format!(
            "{}  {x86_name2}\n{}  {arm_name2}\n",
            mare_binding::update::sha256_hex(&x86_arch2),
            mare_binding::update::sha256_hex(&arm_arch2),
        );
        mock2.route(
            "/releases/latest",
            vec![Resp::status(
                200,
                json!({
                    "tag_name": "v99.1.0",
                    "assets": [
                        { "name": x86_name2, "browser_download_url": format!("{}/dl/{x86_name2}", mock2.base) },
                        { "name": arm_name2, "browser_download_url": format!("{}/dl/{arm_name2}", mock2.base) },
                        { "name": "checksums.txt", "browser_download_url": format!("{}/dl/checksums.txt", mock2.base) }
                    ]
                })
                .to_string(),
            )],
        );
        mock2.route("/dl/checksums.txt", vec![Resp::status(200, checksums2)]);
        let mut r2_x86 = Resp::status(200, "");
        r2_x86.raw = Some(x86_arch2);
        mock2.route(&format!("/dl/{x86_name2}"), vec![r2_x86]);
        let mut r2_arm = Resp::status(200, "");
        r2_arm.raw = Some(arm_arch2);
        mock2.route(&format!("/dl/{arm_name2}"), vec![r2_arm]);

        let url2 = format!("{}/releases/latest", mock2.base);
        let home2 = env.home.path().to_path_buf();
        let other_exe_clone = other_exe.clone();
        let out2 = tokio::task::spawn_blocking(move || {
            let mut cmd = Command::new(&other_exe_clone);
            cmd.env("MARE_HOME", &home2).env("MARE_UPDATE_URL", &url2).args([
                "update",
                "--self",
                "--method",
                "standalone",
                "-y",
                "--json",
            ]);
            run_output(&mut cmd)
        })
        .await
        .unwrap();
        assert!(out2.status.success(), "stderr: {}", String::from_utf8_lossy(&out2.stderr));

        let other_staged =
            mare_binding::update::staging_dir_for_base(&env.home.path().join("state").join("update-staging"), &other_exe)
                .join("staged.json");
        assert!(other_staged.is_file(), "second install must have its own staged.json");
        assert!(staged_file.is_file(), "first install's staged.json must remain intact");
        let first_json: serde_json::Value = serde_json::from_slice(&std::fs::read(&staged_file).unwrap()).unwrap();
        let second_json: serde_json::Value = serde_json::from_slice(&std::fs::read(&other_staged).unwrap()).unwrap();
        assert_eq!(first_json["version"], "99.0.0");
        assert_eq!(second_json["version"], "99.1.0");
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn mare_update_rejects_standalone_override_on_managed_install_before_network() {
    local(async {
        let env = TestEnv::new().await;
        let mock = MockServer::start().await;
        mock.route("/releases/latest", vec![Resp::status(200, r#"{"tag_name":"v99.0.0"}"#)]);

        // Place a copy of the mare binary inside a Homebrew Cellar path so `detect_current()` sees Brew
        // (symlinks resolve back to target/debug on Linux via /proc/self/exe).
        let cellar_bin = env.home.path().join("Cellar").join("mare").join("1.0.0").join("bin");
        std::fs::create_dir_all(&cellar_bin).unwrap();
        let managed_exe = cellar_bin.join("mare");
        std::fs::copy(mare_bin(), &managed_exe).unwrap();

        let url = format!("{}/releases/latest", mock.base);
        let home_path = env.home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = Command::new(&managed_exe);
            cmd.env("MARE_HOME", &home_path).env("MARE_UPDATE_URL", &url).env("MARE_TEST_OFFLINE", "1").args([
                "update",
                "--self",
                "--method",
                "standalone",
                "-y",
                "--json",
            ]);
            run_output(&mut cmd)
        })
        .await
        .unwrap();
        assert!(!out.status.success(), "must refuse --method standalone on brew-managed binary");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("brew"), "stderr should name owning channel brew: {stderr}");
        assert_eq!(mock.count("/releases/latest"), 0, "must reject before any HTTP request");
    })
    .await
}

#[tokio::test]
async fn mare_update_self_uses_shared_semver_release_policy_for_prereleases() {
    local(async {
        let env = TestEnv::new().await;
        let mock = MockServer::start().await;
        // Stable running binary must NOT treat a higher prerelease tag as a newer release.
        mock.route("/releases/latest", vec![Resp::status(200, r#"{"tag_name":"v99.0.0-rc.1"}"#)]);
        let url = format!("{}/releases/latest", mock.base);
        let home_path = env.home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            run_output(mare_cmd().env("MARE_HOME", &home_path).env("MARE_UPDATE_URL", &url).args([
                "update",
                "--self",
                "--method",
                "standalone",
                "-y",
                "--json",
            ]))
        })
        .await
        .unwrap();
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["self_update"]["status"], "up_to_date");
        assert_eq!(report["self_update"]["latest_version"], "99.0.0-rc.1");
    })
    .await
}

#[tokio::test]
async fn mare_update_plugins_updates_unpinned_and_respects_pins() {
    local(async {
        let env = TestEnv::new().await;
        let repo_a = tempfile::tempdir().unwrap();
        let repo_b = tempfile::tempdir().unwrap();
        init_git_repo(repo_a.path(), "alpha", "v1.0.0");
        init_git_repo(repo_b.path(), "beta", "v1.0.0");

        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                "mare.plugins.add {{\n  {{ \"me/alpha\", url = {:?}, version = \"^1\" }},\n  {{ \"me/beta\", url = {:?}, version = \"^1\", pin = true }},\n}}\n",
                repo_a.path().to_string_lossy(),
                repo_b.path().to_string_lossy(),
            ),
        )
        .unwrap();

        // Install initial v1.0.0 checkouts
        let sync = run_output(
            mare_cmd()
                .env("MARE_HOME", env.home.path())
                .args(["plugin", "sync"]),
        );
        assert!(sync.status.success(), "sync failed: {}", String::from_utf8_lossy(&sync.stderr));

        commit_tag(repo_a.path(), "v1.1.0", "new alpha");
        commit_tag(repo_b.path(), "v1.1.0", "new beta");

        let out = run_output(
            mare_cmd()
                .env("MARE_HOME", env.home.path())
                .args(["update", "--plugins", "--json"]),
        );
        assert!(out.status.success(), "update --plugins failed: {}", String::from_utf8_lossy(&out.stderr));
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["plugins"]["status"], "updated");
        assert_eq!(report["plugins"]["reload_reminder"], true);

        let lock: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(env.config_dir().join("mare-lock.json")).unwrap()).unwrap();
        let alpha_v11 = String::from_utf8(
            fixture_git(repo_a.path()).args(["rev-parse", "v1.1.0^{commit}"]).output().unwrap().stdout,
        )
        .unwrap();
        let beta_v10 = String::from_utf8(
            fixture_git(repo_b.path()).args(["rev-parse", "v1.0.0^{commit}"]).output().unwrap().stdout,
        )
        .unwrap();
        assert_eq!(lock["packages"]["me/alpha"]["commit"], alpha_v11.trim());
        assert_eq!(lock["packages"]["me/beta"]["commit"], beta_v10.trim());
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn mare_update_interactive_pty_confirmation_handles_no_yes_and_clean_json() {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    local(async {
        let env = TestEnv::new().await;
        let fake_bin = tempfile::tempdir().unwrap();
        let invoked_log = fake_bin.path().join("invoked.txt");
        let brew_script = fake_bin.path().join("brew");
        std::fs::write(&brew_script, format!("#!/bin/sh\necho \"$@\" >> {}\nexit 0\n", invoked_log.display())).unwrap();
        std::fs::set_permissions(&brew_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let test_path = format!("{}:{}", fake_bin.path().display(), std::env::var("PATH").unwrap_or_default());

        let open_pty = || -> (std::fs::File, std::fs::File) {
            let mut master: RawFd = -1;
            let mut slave: RawFd = -1;
            let mut size = libc::winsize { ws_row: 24, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
            // SAFETY: openpty initializes both descriptors from a valid winsize pointer.
            assert_eq!(
                unsafe {
                    libc::openpty(
                        &mut master,
                        &mut slave,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::addr_of_mut!(size),
                    )
                },
                0
            );
            // SAFETY: master and slave are freshly allocated owned descriptors.
            let master = unsafe { std::fs::File::from_raw_fd(master) };
            let slave = unsafe { std::fs::File::from_raw_fd(slave) };
            // Keep master closed in the child and non-blocking in the parent.
            assert_eq!(unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) }, 0);
            let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
            assert!(flags >= 0);
            assert_eq!(unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) }, 0);
            (master, slave)
        };

        let read_until = |master: &mut std::fs::File, needle: &str| -> String {
            let mut acc = String::new();
            let mut buf = [0u8; 4096];
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                match master.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        acc.push_str(&String::from_utf8_lossy(&buf[..n]));
                        if acc.contains(needle) {
                            return acc;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
            panic!("timed out waiting for `{needle}` on PTY; got: {acc:?}");
        };

        let drain_remaining = |master: &mut std::fs::File, acc: &mut String| {
            let mut buf = [0u8; 4096];
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                match master.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => acc.push_str(&String::from_utf8_lossy(&buf[..n])),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        };

        // 1. Real PTY `[y/N]` answered with `n`: skips without running `brew`.
        {
            let (mut master, slave) = open_pty();
            let mut cmd = mare_cmd();
            cmd.env("MARE_HOME", env.home.path())
                .env("PATH", &test_path)
                .args(["update", "--self", "--method", "brew"])
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::from(slave.try_clone().unwrap()))
                .stderr(Stdio::from(slave));
            let mut child = cmd.spawn().unwrap();
            let mut out = read_until(&mut master, "[y/N]");
            master.write_all(b"n\n").unwrap();
            let status = child.wait().unwrap();
            drain_remaining(&mut master, &mut out);
            assert!(status.success(), "expected exit 0 on `n`, got {status}: {out}");
            assert!(out.contains("Skipped mare self-update."), "expected skip message: {out}");
            assert!(!invoked_log.exists(), "brew must not run when user answers `n`");
        }

        // 2. Real PTY `[y/N]` answered with `y`: runs `brew upgrade mare`.
        {
            let (mut master, slave) = open_pty();
            let mut cmd = mare_cmd();
            cmd.env("MARE_HOME", env.home.path())
                .env("PATH", &test_path)
                .args(["update", "--self", "--method", "brew"])
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::from(slave.try_clone().unwrap()))
                .stderr(Stdio::from(slave));
            let mut child = cmd.spawn().unwrap();
            let mut out = read_until(&mut master, "[y/N]");
            master.write_all(b"y\n").unwrap();
            let status = child.wait().unwrap();
            drain_remaining(&mut master, &mut out);
            assert!(status.success(), "expected exit 0 on `y`, got {status}: {out}");
            assert!(out.contains("Running `brew upgrade mare`"), "expected running banner: {out}");
            assert_eq!(std::fs::read_to_string(&invoked_log).unwrap().trim(), "upgrade mare");
        }

        // 3. Real PTY stdin/stderr + piped stdout with `--json`: prompt goes to stderr, stdout is pure JSON.
        {
            let _ = std::fs::remove_file(&invoked_log);
            let (mut master, slave) = open_pty();
            let mut cmd = mare_cmd();
            cmd.env("MARE_HOME", env.home.path())
                .env("PATH", &test_path)
                .args(["update", "--self", "--method", "brew", "--json"])
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::piped())
                .stderr(Stdio::from(slave));
            let mut child = cmd.spawn().unwrap();
            let prompt = read_until(&mut master, "[y/N]");
            assert!(prompt.contains("brew upgrade mare"), "prompt must appear on stderr PTY: {prompt}");
            master.write_all(b"y\n").unwrap();
            let mut stdout_buf = Vec::new();
            child.stdout.take().unwrap().read_to_end(&mut stdout_buf).unwrap();
            let status = child.wait().unwrap();
            assert!(status.success(), "expected exit 0 on `--json` interactive `y`, got {status}");
            let stdout_str = String::from_utf8_lossy(&stdout_buf);
            assert!(!stdout_str.contains("[y/N]"), "prompt must not pollute `--json` stdout: {stdout_str}");
            let report: serde_json::Value = serde_json::from_slice(&stdout_buf)
                .unwrap_or_else(|e| panic!("`--json` stdout must be pure valid JSON ({e}): {stdout_str}"));
            assert_eq!(report["self_update"]["channel"], "brew");
            assert_eq!(report["self_update"]["status"], "updated");
            assert_eq!(std::fs::read_to_string(&invoked_log).unwrap().trim(), "upgrade mare");
        }
    })
    .await
}

#[tokio::test]
async fn update_check_opt_out_suppresses_background_plugin_and_release_checks() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_NO_UPDATE_CHECK", "1");
        let mock = MockServer::start().await;
        mock.route("/releases/latest", vec![Resp::status(200, r#"{"tag_name":"v99.0.0"}"#)]);
        let url = format!("{}/releases/latest", mock.base);

        let h = env
            .host()
            .builtins(&["update-check"])
            .config(json!({ "plugins": { "update-check": { "url": url } } }))
            .no_session()
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"
            _G.OPT_OUT_NOTICES = 0
            local orig = mare.ui.notify
            mare.ui.notify = function(...) _G.OPT_OUT_NOTICES = _G.OPT_OUT_NOTICES + 1; return orig(...) end
            mare.mode, mare.debug_build = "tui", false
            C.cordis:get("bus"):emit("ui/ready", {})
            "#,
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(mock.count("/releases/latest"), 0, "MARE_NO_UPDATE_CHECK=1 must suppress release check");
        assert_eq!(eval::<i64>(&h, "return _G.OPT_OUT_NOTICES").await, 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mare_offline_blocks_plugin_check_and_startup_clone_while_keeping_installed() {
    local(async {
        let mut env = TestEnv::new().await;
        let repo_ok = tempfile::tempdir().unwrap();
        let repo_missing = tempfile::tempdir().unwrap();
        init_git_repo(repo_ok.path(), "installed_ok", "v1.0.0");
        init_git_repo(repo_missing.path(), "missing_remote", "v1.0.0");

        // Install only repo_ok first
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                "mare.plugins.add {{\n  {{ \"me/installed\", url = {:?}, version = \"^1\" }},\n}}\n",
                repo_ok.path().to_string_lossy(),
            ),
        )
        .unwrap();
        let home_sync = env.home.path().to_path_buf();
        let sync = tokio::task::spawn_blocking(move || {
            run_output(mare_cmd().env("MARE_HOME", &home_sync).args(["plugin", "sync"]))
        })
        .await
        .unwrap();
        assert!(sync.status.success(), "sync failed: {}", String::from_utf8_lossy(&sync.stderr));

        // Now add repo_missing to init.lua and enable MARE_OFFLINE=1
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                "mare.plugins.add {{\n  {{ \"me/installed\", url = {:?}, version = \"^1\" }},\n  {{ \"me/missing\", url = {:?}, version = \"^1\" }},\n}}\n",
                repo_ok.path().to_string_lossy(),
                repo_missing.path().to_string_lossy(),
            ),
        )
        .unwrap();

        // Explicit `mare plugin check` under MARE_OFFLINE=1 fails cleanly without fetching
        let chk = run_output(
            mare_cmd()
                .env("MARE_HOME", env.home.path())
                .env("MARE_OFFLINE", "1")
                .args(["plugin", "check"]),
        );
        assert!(!chk.status.success());
        assert!(String::from_utf8_lossy(&chk.stderr).contains("MARE_OFFLINE"));

        // Offline startup skips missing clone while still loading already-installed plugin cleanly
        env.set_var("MARE_OFFLINE", "1");
        let h = mare_host::Host::new(env.host().user_config(false).faux(json!([])).no_session().opts)
            .await
            .unwrap();
        let problems = h.kernel.problems();
        assert!(
            problems.iter().any(|p| p.contains("me/missing") && p.contains("MARE_OFFLINE")),
            "expected offline notice for missing package: {problems:?}"
        );
        let warnings = h.plugin_warnings();
        assert!(
            warnings.iter().any(|w| w.contains("me/missing") && w.contains("MARE_OFFLINE")),
            "expected offline warning for missing package: {warnings:?}"
        );
        let ok_active: bool = eval(&h, "return mare.plugins.status('installed_ok').active").await;
        assert!(ok_active, "installed plugin must load offline");
        h.shutdown().await;
    })
    .await
}

/// Issue #901: `mare update --method bogus --self --json` emits structured JSON `{ "error": ... }`
/// on stdout, keeps `mare:` error on stderr, and exits 2.
#[test]
fn update_json_error_emits_valid_json_on_stdout_and_exits_2() {
    let home = tempfile::tempdir().unwrap();
    let out =
        mare_cmd().args(["update", "--self", "--method", "bogus", "--json"]).env("MARE_HOME", home.path()).run_output();
    assert_eq!(out.status.code(), Some(2), "unknown --method must exit 2");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("expected JSON error on stdout ({e}): {stdout}"));
    assert!(
        parsed["error"].as_str().is_some_and(|m| m.contains("bogus")),
        "expected JSON error describing unknown method: {parsed}"
    );
    assert!(stderr.contains("mare:"), "expected mare: diagnostic on stderr: {stderr}");

    // Plain-text unknown `--method` also exits 2 (usage parity with `--json`).
    let plain = mare_cmd().args(["update", "--self", "--method", "bogus"]).env("MARE_HOME", home.path()).run_output();
    assert_eq!(plain.status.code(), Some(2), "plain-text unknown --method must also exit 2");
    assert!(plain.stdout.is_empty(), "plain-text error must not write to stdout");
    let plain_err = String::from_utf8_lossy(&plain.stderr);
    assert!(plain_err.contains("mare:") && plain_err.contains("bogus"), "got stderr: {plain_err:?}");
}
