//! Interactive start with packages: first frame and input come before a slow install.

use super::*;

#[tokio::test]
async fn interactive_start_waits_for_first_frame_before_installing_required_package() {
    local(async {
        let env = TestEnv::new().await;
        let repo = package_repo("startup_probe", None, "v1.0.0");
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                "mare.setup {{ model = 'faux/echo' }}; mare.packages {{ {{ 'me/startup', url = {:?} }} }}",
                repo.path().to_string_lossy()
            ),
        )
        .unwrap();
        let opts = env.host().user_config(false).no_session().opts;
        let ui = mare_shared::ui::UiShared::new();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let startup = tokio::task::spawn_local(mare_host::Host::with_ui_first_frame(opts, ui, tx));
        let mare_host::InstallStart { shown, mut progress } =
            tokio::time::timeout(std::time::Duration::from_secs(WAIT_SECS), rx).await.unwrap().unwrap();
        assert!(!startup.is_finished(), "host must wait for the input frame");
        assert!(mare_pkg::installed(&json!({ "packages": [{ "name": "me/startup", "url": repo.path() }] })).is_empty());
        shown.send(()).unwrap();
        let h = tokio::time::timeout(std::time::Duration::from_secs(30), startup).await.unwrap().unwrap().unwrap();
        // the activity area's progress lines (SPEC §3.3), closed once installation is over
        let mut lines = vec![];
        while let Some(l) = progress.recv().await {
            lines.push(l);
        }
        assert_eq!(
            lines,
            ["Installing packages (0/1): me/startup", "Installing packages (1/1): me/startup done"],
            "{lines:?}"
        );
        assert!(eval::<bool>(&h, "return mare.g.startup_probe == true").await);
        assert!(h.kernel.plugin_status().iter().any(|(name, _, active)| name == "permissions" && *active));
        assert!(h.prompt("hello", json!({})).await.unwrap()["error"].is_null());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn interactive_start_blocks_requests_for_a_missing_package() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        let missing = env.cwd.join("no-such-local-repo.git");
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                "mare.setup {{ model = 'faux/echo' }}; mare.packages {{ {{ 'me/missing', url = {:?} }} }}",
                missing.to_string_lossy()
            ),
        )
        .unwrap();
        let opts = env.host().user_config(false).no_session().opts;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let startup =
            tokio::task::spawn_local(mare_host::Host::with_ui_first_frame(opts, mare_shared::ui::UiShared::new(), tx));
        tokio::time::timeout(std::time::Duration::from_secs(WAIT_SECS), rx)
            .await
            .unwrap()
            .unwrap()
            .shown
            .send(())
            .unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), startup).await.unwrap().unwrap();
        let h = result.expect("startup must not refuse a missing package");
        let reason = blocked_reason(&h).await.expect("the first request is blocked");
        assert!(reason.contains("required packages unavailable") && reason.contains("me/missing"), "{reason}");
        h.shutdown().await;
    })
    .await
}

// Unix-only: drives the TUI through openpty and stalls `git` with an sh wrapper on PATH
#[cfg(unix)]
#[tokio::test]
async fn interactive_frame_and_input_precede_slow_package_install() {
    use std::io::{Read, Write};
    use std::os::fd::{FromRawFd, RawFd};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    local(async {
        let env = TestEnv::new().await;
        let repo = package_repo("slow_start", None, "v1.0.0");
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), format!(
            "mare.setup {{ model = 'faux/echo', logo = false }}; mare.packages {{ {{ 'me/slow', url = {:?} }} }}",
            repo.path().to_string_lossy()
        )).unwrap();
        let real_git = Command::new("which").arg("git").output().unwrap();
        let real_git = String::from_utf8(real_git.stdout).unwrap().trim().to_string();
        let bin = env.home.path().join("test-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let wrapper = bin.join("git");
        std::fs::write(&wrapper, format!("#!/bin/sh\nprintf started > \"$MARE_TEST_GIT_STARTED\"\nwhile [ ! -f \"$MARE_TEST_GIT_RELEASE\" ]; do /bin/sleep 0.05; done\nexec {:?} \"$@\"\n", real_git)).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = env.home.path().join("git-started");
        let release = env.home.path().join("git-release");
        let mut master: RawFd = -1;
        let mut slave: RawFd = -1;
        let mut size = libc::winsize { ws_row: 30, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: openpty writes two descriptors and uses a valid winsize; the descriptors are
        // transferred to owned File values exactly once below.
        assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::addr_of_mut!(size)) }, 0);
        // SAFETY: openpty returned valid owned descriptors; dup creates distinct owned handles.
        let mut master = unsafe { std::fs::File::from_raw_fd(master) };
        let slave = unsafe { std::fs::File::from_raw_fd(slave) };
        let flags = unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&master), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&master), libc::F_SETFL, flags | libc::O_NONBLOCK) }, 0);
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let temporary = env.home.path().join("tmp");
        std::fs::create_dir(&temporary).unwrap();
        let mut child = ChildGroup(mare_cmd().arg("--no-session")
            .env("MARE_HOME", env.home.path()).env("MARE_NO_TERM_PROBE", "1")
            .env("TMPDIR", &temporary).env("TEMP", &temporary).env("TMP", &temporary)
            .env("MARE_TEST_GIT_STARTED", &started).env("MARE_TEST_GIT_RELEASE", &release)
            .env("PATH", path).env("TERM", "xterm-256color")
            .current_dir(&env.cwd).process_group(0)
            .stdin(Stdio::from(slave.try_clone().unwrap())).stdout(Stdio::from(slave.try_clone().unwrap())).stderr(Stdio::from(slave))
            .spawn().unwrap());
        let mut parser = vt100::Parser::new(std::num::NonZeroU16::new(30).unwrap(), std::num::NonZeroU16::new(100).unwrap(), 2000);
        let mut bytes = [0u8; 8192];
        let start = Instant::now();
        // Enter during the install sends nothing and holds nothing (pi `handleStartupSubmit`): the
        // text stays in the input box; once startup is ready nothing goes on its own, and Enter
        // sends it
        let mut typed = false;
        let mut released = false;
        let mut ready_at: Option<Instant> = None;
        let mut last_enter = Instant::now();
        let mut answered = false;
        while start.elapsed() < Duration::from_secs(30) {
            match master.read(&mut bytes) {
                Ok(n) if n > 0 => parser.process(&bytes[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {},
                Ok(_) => {},
                Err(e) => panic!("reading startup pty: {e}"),
            }
            let screen = parser.screen().contents();
            if started.exists() && screen.contains("Installing packages (0/1): me/slow") && !typed {
                master.write_all(b"hello\r").unwrap();
                typed = true;
            }
            if typed && screen.contains("startup is still in progress") && screen.contains("hello") && !released {
                assert!(!screen.contains("echo: hello"), "request started before installation: {screen}");
                std::fs::write(&release, "go").unwrap();
                released = true;
            }
            if released && ready_at.is_none() && !screen.contains("Installing packages") {
                ready_at = Some(Instant::now());
            }
            if let Some(at) = ready_at {
                if at.elapsed() < Duration::from_millis(800) {
                    assert!(!screen.contains("echo: hello"), "sent on its own after the install: {screen}");
                } else if last_enter.elapsed() > Duration::from_millis(300) {
                    // Enter until startup (trust, session) is ready: a refused Enter keeps the text
                    master.write_all(b"\r").unwrap();
                    last_enter = Instant::now();
                }
            }
            if released && screen.contains("echo: hello") { answered = true; break; }
            if let Some(status) = child.0.try_wait().unwrap() { panic!("mare exited {status}; screen: {screen}"); }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let screen = parser.screen().contents();
        drop(child);
        assert!(typed && released && answered, "typed={typed} released={released} answered={answered}; screen: {screen}");
    }).await
}

#[tokio::test]
async fn interactive_start_blocks_requests_for_a_failed_package_plugin() {
    local(async {
        let env = TestEnv::new().await;
        let repo = package_repo("broken_start", None, "v1.0.0");
        std::fs::write(
            repo.path().join("plugins/broken_start/init.lua"),
            "return { name = 'broken_start', cordis = true, apply = function() error('startup plugin sentinel') end }",
        )
        .unwrap();
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", "break plugin"]);
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                "mare.setup {{ model = 'faux/echo' }}; mare.packages {{ {{ 'me/broken', url = {:?}, branch = 'main' }} }}",
                repo.path().to_string_lossy()
            ),
        )
        .unwrap();
        let opts = env.host().user_config(false).no_session().opts;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let startup =
            tokio::task::spawn_local(mare_host::Host::with_ui_first_frame(opts, mare_shared::ui::UiShared::new(), tx));
        tokio::time::timeout(std::time::Duration::from_secs(WAIT_SECS), rx).await.unwrap().unwrap().shown.send(()).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), startup).await.unwrap().unwrap();
        let h = result.expect("startup must not refuse a failed plugin");
        let reason = blocked_reason(&h).await.expect("the first request is blocked");
        assert!(reason.contains("broken_start") && reason.contains("failed to start"), "{reason}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn noninteractive_modes_block_requests_for_an_unavailable_package() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        let missing = env.cwd.join("missing-required-directory");
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                "mare.setup {{ model = 'faux/echo' }}; mare.packages {{ {{ dir = {:?}, name = 'local-missing' }} }}",
                missing.to_string_lossy()
            ),
        )
        .unwrap();
        for mode in [
            mare_shared::ui::Mode::Print,
            mare_shared::ui::Mode::Json,
            mare_shared::ui::Mode::Rpc,
            mare_shared::ui::Mode::Acp,
        ] {
            let mut opts = env.host().user_config(false).no_session().opts;
            opts.mode = mode;
            let h = mare_host::Host::new(opts).await.expect("startup must not refuse a missing package");
            let reason = blocked_reason(&h).await.unwrap_or_else(|| panic!("{mode:?} accepted a missing package"));
            assert!(reason.contains("local-missing"), "{mode:?}: {reason}");
            let prompt = h.prompt("hello", json!({})).await.unwrap();
            assert!(prompt.to_string().contains("local-missing"), "{mode:?}: {prompt}");
            h.shutdown().await;
        }
    })
    .await
}
