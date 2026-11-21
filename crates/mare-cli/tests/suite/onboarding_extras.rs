//! First-open extras onboarding, exercised through the virtual TUI.

use super::*;

const OFFER: &str = "Choose optional extras";

async fn start(env: TestEnv, load_init: bool) -> Term {
    start_with(env, load_init, json!({}), json!({})).await
}

async fn start_with(env: TestEnv, load_init: bool, config: Value, args: Value) -> Term {
    let mut b = env.host().faux(json!([])).user_plugins().config(json!({ "logo": false })).config(config).args(args);
    b.opts.load_init = load_init;
    b.opts.mode = Mode::Tui;
    let owned = OwnedVt::new(env, b.opts, 110, 32).await;
    let mut t = Term { owned, parser: vt100::Parser::new(nz(32), nz(110), 2000), ended: 0 };
    t.step().await;
    t
}

async fn stop(mut t: Term) -> TestEnv {
    let mut resources = t.owned.0.take().unwrap();
    resources.vt.shutdown().await;
    resources._env
}

fn state(t: &Term) -> Value {
    serde_json::from_slice(&std::fs::read(t._env.home.path().join("state/state.json")).unwrap()).unwrap()
}

async fn choose_now(t: &mut Term) {
    t.until(OFFER, |s| s.contains(OFFER)).await;
    t.key(KeyCode::Enter, Modifiers::NONE);
    t.until("lang extras", |s| s.contains("lang.rust") && s.contains("lang.alt")).await;
}

fn down(t: &mut Term, count: usize) {
    for _ in 0..count {
        t.key(KeyCode::Down, Modifiers::NONE);
    }
    t.key(KeyCode::Enter, Modifiers::NONE);
}

async fn settled(t: &mut Term) {
    for _ in 0..20 {
        t.step().await;
        // sleep-ok: pump async/TUI steps to verify no delayed offer or sync runs
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn credentials_do_not_suppress_the_first_extras_offer() {
    local(async {
        // The faux provider has credentials, so no login step is required.
        let mut env = TestEnv::new().await;
        env.set_var("OPENAI_API_KEY", "onboarding-test-key");
        let mut t = start(env, false).await;
        t.until(OFFER, |s| s.contains(OFFER)).await;
        assert!(!t.screen().contains("pick a provider to log in"));
    })
    .await
}

#[tokio::test]
async fn disabled_offer_neither_asks_nor_writes_state() {
    local(async {
        let env = TestEnv::new().await;
        let mut t = start_with(env, false, json!({"plugins": {"onboarding": {"extras": false}}}), json!({})).await;
        settled(&mut t).await;
        assert!(!t.screen().contains(OFFER));
        let path = t._env.home.path().join("state/state.json");
        let st = std::fs::read_to_string(path).unwrap_or_default();
        assert!(!st.contains("\"extras\""), "{st}");
    })
    .await
}

#[tokio::test]
async fn absent_pkg_service_leaves_onboarding_state_untouched() {
    local(async {
        let env = TestEnv::new().await;
        let mut t = start_with(env, false, json!({"plugins": {"pkg": {"enabled": false}}}), json!({})).await;
        settled(&mut t).await;
        assert!(!t.screen().contains(OFFER));
        let path = t._env.home.path().join("state/state.json");
        assert!(!std::fs::read_to_string(path).unwrap_or_default().contains("\"extras\""));
    })
    .await
}

#[tokio::test]
async fn resumed_session_does_not_ask_or_write_state() {
    local(async {
        let env = TestEnv::new().await;
        env.write_session(
            "saved.jsonl",
            &[json!({ "type": "message", "id": "m1", "parent": null,
                "message": { "role": "user", "content": [{ "type": "text", "text": "previous session" }] } })],
        );
        let mut t = start_with(env, false, json!({}), json!({"continue": true})).await;
        t.until("resumed session", |s| s.contains("previous session")).await;
        settled(&mut t).await;
        assert!(!t.screen().contains(OFFER));
        let path = t._env.home.path().join("state/state.json");
        assert!(!std::fs::read_to_string(path).unwrap_or_default().contains("\"extras\""));
    })
    .await
}

#[tokio::test]
async fn child_agent_has_no_extras_question_or_output() {
    local(async {
        let mut t = Term::new(json!([]), 100, 30).await;
        settled(&mut t).await;
        let child: String = tokio::time::timeout(
            Duration::from_secs(20),
            eval(
                &t.vt.host,
                r#"local a = mare.subagent.spawn({prompt="child probe", no_session=true,
                     config={model="faux/echo", plugins={onboarding={extras=true},
                       ["provider-faux"]={script_json='[{"text":"child-ok"}]'}}}})
                   return mare.json.encode(a:wait())"#,
            ),
        )
        .await
        .expect("child must finish without a UI question");
        assert!(child.contains("child-ok"), "{child}");
        assert!(!child.to_lowercase().contains("extras"), "{child}");
        assert!(!t.history().contains(OFFER));
        let path = t._env.home.path().join("state/state.json");
        assert!(!std::fs::read_to_string(path).unwrap_or_default().contains("\"extras\""));
    })
    .await
}

#[tokio::test]
async fn existing_extras_or_answer_suppress_offer_and_existing_file_is_recorded() {
    local(Box::pin(async {
        let env = Box::pin(async {
            let env = TestEnv::new().await;
            std::fs::create_dir_all(env.config_dir()).unwrap();
            std::fs::write(env.config_dir().join("extras.json"), r#"{"version":1,"extras":[]}"#).unwrap();
            let mut t = start(env, false).await;
            t.until_vt("chosen state", |t| {
                std::fs::read_to_string(t._env.home.path().join("state/state.json")).is_ok_and(|s| s.contains("chosen"))
            })
            .await;
            assert_eq!(state(&t)["onboarding"]["extras"]["result"], "chosen");
            assert!(!t.screen().contains(OFFER));
            stop(t).await
        })
        .await;
        let env = Box::pin(async move {
            std::fs::remove_file(env.config_dir().join("extras.json")).unwrap();
            let mut t = start(env, false).await;
            t.until_vt("startup", |t| !t.vt.starting()).await;
            settled(&mut t).await;
            assert!(!t.screen().contains(OFFER));
            stop(t).await
        })
        .await;
        let env = Box::pin(async move {
            std::fs::remove_file(env.home.path().join("state/state.json")).unwrap();
            let mut t = start(env, false).await;
            t.until(OFFER, |s| s.contains(OFFER)).await;
            down(&mut t, 1); // explicit Skip
            t.until_vt("skipped state", |t| {
                std::fs::read_to_string(t._env.home.path().join("state/state.json"))
                    .is_ok_and(|s| s.contains("skipped"))
            })
            .await;
            stop(t).await
        })
        .await;
        Box::pin(async move {
            let mut t = start(env, false).await;
            settled(&mut t).await;
            assert!(!t.screen().contains(OFFER));
        })
        .await;
    }))
    .await
}

#[tokio::test]
async fn first_answer_is_saved_before_install_and_escape_counts_as_skip() {
    local(async {
        let mut env = TestEnv::new().await;
        let _catalog = super::super::packages::catalog(&mut env);
        let mut t = start(env, false).await;
        choose_now(&mut t).await;
        assert_eq!(state(&t)["onboarding"]["extras"]["result"], "chosen", "must persist before installation");
        let env = stop(t).await;
        let mut t = start(env, false).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        settled(&mut t).await;
        assert!(!t.screen().contains(OFFER));
        let env = stop(t).await;
        std::fs::remove_file(env.home.path().join("state/state.json")).unwrap();
        let mut t = start(env, false).await;
        t.until(OFFER, |s| s.contains(OFFER)).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("skip saved", |t| {
            std::fs::read_to_string(t._env.home.path().join("state/state.json")).is_ok_and(|s| s.contains("skipped"))
        })
        .await;
        assert_eq!(state(&t)["onboarding"]["extras"]["result"], "skipped");
        let env = stop(t).await;
        let mut t = start(env, false).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        settled(&mut t).await;
        assert!(!t.screen().contains(OFFER));
    })
    .await
}

#[tokio::test]
async fn recommended_is_first_unchecked_and_empty_selection_does_not_sync() {
    local(async {
        let mut env = TestEnv::new().await;
        let _catalog = super::super::packages::catalog(&mut env);
        std::fs::write(env.cwd.join("Cargo.toml"), "[package]\n").unwrap();
        let mut t = start(env, false).await;
        choose_now(&mut t).await;
        let screen = t.screen();
        assert!(screen.contains("[ ] lang.rust (recommended)"), "{screen}");
        assert!(screen.find("lang.rust") < screen.find("lang.alt"), "{screen}");
        down(&mut t, 2); // Done in lang
        t.until("tools extras", |s| s.contains("[ ] tools.docs")).await;
        down(&mut t, 1); // Done in tools
        t.until("empty summary", |s| s.contains("Enabled: none")).await;
        assert!(!t.history().contains("Install selected extras"), "{}", t.screen());
        assert!(!t._env.config_dir().join("extras.json").exists());
        assert!(!t._env.config_dir().join("mare-lock.json").exists());
    })
    .await
}

#[tokio::test]
async fn large_catalog_opens_the_extras_panel() {
    local(async {
        let mut env = TestEnv::new().await;
        let catalog = super::super::packages::catalog(&mut env);
        for n in 0..31 {
            let dir = catalog.path().join("plugins").join(format!("extra{n}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("mare-pkg.toml"), "category = 'tools'\ndescription = 'extra'\n").unwrap();
            std::fs::write(dir.join("init.lua"), format!("return {{ name = 'extra{n}' }}\n")).unwrap();
        }
        for args in [
            vec!["add", "-A"],
            vec!["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-qm", "large"],
        ] {
            let out = fixture_git(catalog.path()).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        }
        let package = super::super::packages::package_repo("rust_tools", None, "v1.0.0");
        super::super::packages::package_mirror(&mut env, &package.path().display().to_string());
        let mut t = start(env, false).await;
        t.until(OFFER, |s| s.contains(OFFER)).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("packages panel", |s| s.contains("Packages (type to filter)")).await;
        assert!(t.screen().contains("Extras"), "{}", t.screen());
        t.vt.type_str("lang.rust");
        t.until("filtered lang.rust", |s| s.contains("/ lang.rust")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("sync done", |s| s.contains("pkg sync — done")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("installed summary", |s| s.contains("Installed:")).await;
        let screen = t.screen();
        let installed = screen.lines().find(|line| line.contains("Installed:")).unwrap();
        assert!(installed.contains("someone/rust-tools"), "{screen}");
        assert_eq!(state(&t)["onboarding"]["extras"]["result"], "chosen");
    })
    .await
}

#[tokio::test]
async fn selected_extras_are_installed_and_loaded_after_reload() {
    local(async {
        let mut env = TestEnv::new().await;
        let _catalog = super::super::packages::catalog(&mut env);
        let package = super::super::packages::package_repo("rust_tools", None, "v1.0.0");
        super::super::packages::package_mirror(&mut env, &package.path().display().to_string());
        std::fs::write(env.cwd.join("Cargo.toml"), "[package]\n").unwrap();
        let mut t = start(env, false).await;
        choose_now(&mut t).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("rust selected", |s| s.contains("[x] lang.rust")).await;
        down(&mut t, 2);
        t.until("tools extras", |s| s.contains("[ ] tools.docs")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("docs selected", |s| s.contains("[x] tools.docs")).await;
        down(&mut t, 1);
        t.until("installation confirmation", |s| s.contains("Install selected extras")).await;
        assert!(t.screen().contains("permissions"), "{}", t.screen());
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("installation summary", |s| s.contains("Installed:")).await;
        let extras: Value =
            serde_json::from_slice(&std::fs::read(t._env.config_dir().join("extras.json")).unwrap()).unwrap();
        assert_eq!(extras["extras"], json!(["lang.rust", "tools.docs"]));
        let lock: Value =
            serde_json::from_slice(&std::fs::read(t._env.config_dir().join("mare-lock.json")).unwrap()).unwrap();
        assert!(lock["packages"]["someone/rust-tools"].is_object(), "{lock}");
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            t.step().await;
            if eval::<bool>(
                &t.vt.host,
                "return mare.plugins.status('rust').active and mare.plugins.status('docs').active",
            )
            .await
            {
                break;
            }
            assert!(Instant::now() < deadline, "plugins did not load: {}", t.screen());
            // sleep-ok: poll plugin activation status until 30s deadline
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
}

#[tokio::test]
async fn failed_package_is_reported_without_rolling_back_the_selection() {
    local(async {
        let mut env = TestEnv::new().await;
        let _catalog = super::super::packages::catalog(&mut env);
        super::super::packages::package_mirror(&mut env, "/missing-rust-tools-repository");
        std::fs::write(env.cwd.join("Cargo.toml"), "[package]\n").unwrap();
        let mut t = start(env, false).await;
        choose_now(&mut t).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("rust selected", |s| s.contains("[x] lang.rust")).await;
        down(&mut t, 2);
        t.until("tools extras", |s| s.contains("[ ] tools.docs")).await;
        down(&mut t, 1);
        t.until("installation confirmation", |s| s.contains("Install selected extras")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("failed summary", |s| s.contains("Failed:")).await;
        let screen = t.screen();
        let failed = screen.lines().find(|line| line.contains("Failed:")).unwrap();
        assert!(failed.contains("someone/rust-tools"), "{screen}");
        let extras: Value =
            serde_json::from_slice(&std::fs::read(t._env.config_dir().join("extras.json")).unwrap()).unwrap();
        assert_eq!(extras["extras"], json!(["lang.rust"]));
    })
    .await
}

#[tokio::test]
async fn offline_retry_stops_after_three_attempts() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("GIT_CONFIG_COUNT", "1");
        env.set_var("GIT_CONFIG_KEY_0", "url.file:///does-not-exist-mare-catalog.insteadOf");
        env.set_var("GIT_CONFIG_VALUE_0", "https://github.com/signalridge/mare-plugins.git");
        for attempt in 1..=3 {
            let mut t = start(env, false).await;
            t.until(OFFER, |s| s.contains(OFFER)).await;
            t.key(KeyCode::Enter, Modifiers::NONE);
            t.until_vt("unavailable saved", |t| {
                std::fs::read_to_string(t._env.home.path().join("state/state.json"))
                    .is_ok_and(|s| s.contains("unavailable"))
            })
            .await;
            assert_eq!(state(&t)["onboarding"]["extras"]["tries"], attempt);
            t.until("unavailable notice", |s| s.contains("Extras catalog unavailable:")).await;
            assert_eq!(t.screen().matches("Extras catalog unavailable:").count(), 1, "{}", t.screen());
            assert!(!t._env.config_dir().join("extras.json").exists());
            env = stop(t).await;
        }
        let mut t = start(env, false).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        settled(&mut t).await;
        assert!(!t.screen().contains(OFFER));
    })
    .await
}

#[tokio::test]
async fn missing_git_is_reported_as_the_unavailable_cause() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("PATH", env.cwd.clone());
        let mut t = start(env, false).await;
        t.until(OFFER, |s| s.contains(OFFER)).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("unavailable notice", |s| s.contains("Extras catalog unavailable:")).await;
        let screen = t.screen();
        assert!(screen.contains("git is") && screen.contains("required"), "{screen}");
        assert_eq!(state(&t)["onboarding"]["extras"]["result"], "unavailable");
        assert!(!t._env.config_dir().join("extras.json").exists());
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn an_old_git_reports_the_actual_fetch_error() {
    use std::os::unix::fs::PermissionsExt;
    local(async {
        let mut env = TestEnv::new().await;
        let bin = env.cwd.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let git = bin.join("git");
        std::fs::write(
            &git,
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"--version\" ]; then echo 'git version 2.18.0'; exit 0; fi\ndone\necho 'old-git-fetch-error' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
        env.set_var("PATH", &bin);
        let mut t = start(env, false).await;
        t.until(OFFER, |s| s.contains(OFFER)).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("unavailable notice", |s| s.contains("Extras catalog unavailable:")).await;
        let screen = t.screen();
        assert!(screen.contains("old-git-fetch-error"), "{screen}");
    })
    .await
}

#[tokio::test]
async fn headless_is_quiet_and_doctor_reports_only_the_unanswered_step() {
    let home = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        let out = mare_cmd()
            .args(["-p", "--model", "faux/echo", "--no-session", "hello"])
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(!String::from_utf8_lossy(&out.stdout).to_lowercase().contains("extras"));
        assert!(!String::from_utf8_lossy(&out.stderr).to_lowercase().contains("extras"));
    }
    let doctor = || {
        let out = mare_cmd().arg("doctor").env("MARE_HOME", home.path()).current_dir(home.path()).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let has_hint = |text: &str| text.lines().any(|line| line.contains("extras") && line.contains("not chosen yet"));
    let before = doctor();
    assert!(has_hint(&before), "{before}");
    std::fs::create_dir_all(home.path().join("state")).unwrap();
    std::fs::write(
        home.path().join("state/state.json"),
        r#"{"version":1,"onboarding":{"extras":{"v":1,"result":"skipped"}}}"#,
    )
    .unwrap();
    assert!(!has_hint(&doctor()));
}

#[tokio::test]
async fn conflicting_selection_enables_only_the_first_and_explains_refusal() {
    local(async {
        let mut env = TestEnv::new().await;
        let _catalog = super::super::packages::catalog(&mut env);
        let package = super::super::packages::package_repo("rust_tools", None, "v1.0.0");
        super::super::packages::package_mirror(&mut env, &package.path().display().to_string());
        std::fs::write(env.cwd.join("Cargo.toml"), "[package]\n").unwrap();
        let mut t = start(env, false).await;
        choose_now(&mut t).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("rust selected", |s| s.contains("[x] lang.rust")).await;
        down(&mut t, 1);
        t.until("alt selected", |s| s.contains("[x] lang.alt")).await;
        down(&mut t, 1);
        t.until("tools extras", |s| s.contains("[ ] tools.docs")).await;
        down(&mut t, 1);
        t.until("installation confirmation", |s| s.contains("Install selected extras")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("conflicts notice", |s| s.contains("conflicts")).await;
        assert!(t.screen().contains("lang.alt"));
        let extras: Value =
            serde_json::from_slice(&std::fs::read(t._env.config_dir().join("extras.json")).unwrap()).unwrap();
        assert_eq!(extras["extras"], json!(["lang.rust"]));
    })
    .await
}

#[tokio::test]
async fn rpc_with_a_connected_ui_never_requests_extras_questions() {
    let home = tempfile::tempdir().unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut rpc = TimedLineRpc::new(std::io::BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let mut requests = Vec::new();
    let init = rpc.call("initialize", json!({"capabilities": {"ui": true}}), |m| {
        requests.push(m["method"].as_str().unwrap_or_default().to_string());
        json!(null)
    });
    assert!(init.get("error").is_none(), "{init}");
    let response = rpc.call("commands.run", json!({"line": "/help"}), |m| {
        requests.push(m["method"].as_str().unwrap_or_default().to_string());
        json!(null)
    });
    assert!(response.get("error").is_none(), "{response}");
    assert!(!requests.iter().any(|method| method == "ui.questions" || method == "ui.select"), "{requests:?}");
    drop(rpc);
    child.kill().unwrap();
    child.wait().unwrap();
    let path = home.path().join("state/state.json");
    assert!(!std::fs::read_to_string(path).unwrap_or_default().contains("\"extras\""));
}

#[tokio::test]
async fn hand_declared_extra_is_not_offered() {
    local(async {
        let mut env = TestEnv::new().await;
        let _catalog = super::super::packages::catalog(&mut env);
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.packages { { 'signalridge/mare-plugins', only = { 'docs' } } }",
        )
        .unwrap();
        let mut t = start(env, true).await;
        choose_now(&mut t).await;
        down(&mut t, 2);
        t.until("empty summary", |s| s.contains("Enabled: none")).await;
        assert!(!t.history().contains("tools.docs"), "{}", t.screen());
    })
    .await
}

#[cfg(unix)]
fn install_git_wrapper(env: &mut TestEnv, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let real_git =
        std::env::split_paths(&orig_path).map(|d| d.join("git")).find(|p| p.is_file()).expect("git must exist on PATH");
    let bin = env.cwd.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let git = bin.join("git");
    std::fs::write(&git, format!("#!/bin/sh\nREAL_GIT={:?}\n{body}", real_git.display())).unwrap();
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
    env.set_var("PATH", format!("{}:{orig_path}", bin.display()));
}

#[cfg(unix)]
#[tokio::test]
async fn ctrl_c_cancels_catalog_fetch() {
    local(async {
        let mut env = TestEnv::new().await;
        let started = env.cwd.join("catalog.started");
        install_git_wrapper(
            &mut env,
            &format!(
                "for a in \"$@\"; do\n  case \"$a\" in\n    *mare-plugins*) touch {:?}; exec sleep 60;;\n  esac\ndone\nexec \"$REAL_GIT\" \"$@\"\n",
                started.display()
            ),
        );
        let mut t = start(env, false).await;
        t.until(OFFER, |s| s.contains(OFFER)).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("catalog fetch started", |_| started.exists()).await;
        t.ctrl('c');
        t.until("catalog cancelled", |s| s.contains("Extras catalog unavailable:")).await;
        assert_eq!(state(&t)["onboarding"]["extras"]["result"], "unavailable");
        assert!(!t._env.config_dir().join("extras.json").exists());
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn failed_sync_does_not_reload() {
    local(async {
        let mut env = TestEnv::new().await;
        let _catalog = super::super::packages::catalog(&mut env);
        let package = super::super::packages::package_repo("rust_tools", None, "v1.0.0");
        super::super::packages::package_mirror(&mut env, &package.path().display().to_string());
        std::fs::write(env.cwd.join("Cargo.toml"), "[package]\n").unwrap();
        let clones = env.cwd.join("rust_tools.clones");
        install_git_wrapper(
            &mut env,
            &format!(
                "is_clone=0; is_pkg=0\nfor a in \"$@\"; do\n  case \"$a\" in clone) is_clone=1;; *rust-tools*) is_pkg=1;; esac\ndone\nif [ \"$is_clone\" = 1 ] && [ \"$is_pkg\" = 1 ]; then\n  echo clone >> {:?}\n  if [ \"$(wc -l < {:?})\" -eq 1 ]; then\n    echo 'first-clone-failed' >&2\n    exit 1\n  fi\nfi\nexec \"$REAL_GIT\" \"$@\"\n",
                clones.display(),
                clones.display()
            ),
        );
        let mut t = start(env, true).await;
        choose_now(&mut t).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("rust selected", |s| s.contains("[x] lang.rust")).await;
        down(&mut t, 2);
        t.until("tools extras", |s| s.contains("[ ] tools.docs")).await;
        down(&mut t, 1);
        t.until("installation confirmation", |s| s.contains("Install selected extras")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("failed summary", |s| s.contains("Failed:")).await;
        settled(&mut t).await;
        assert_eq!(std::fs::read_to_string(&clones).unwrap_or_default().lines().count(), 1);
        let lock = std::fs::read_to_string(t._env.config_dir().join("mare-lock.json")).unwrap_or_default();
        assert!(!lock.contains("someone/rust-tools"), "{lock}");
        assert!(eval::<bool>(&t.vt.host, "local s = mare.plugins.status('rust'); return not s.defined and not s.active").await);
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn ctrl_c_cancels_sync_without_reloading() {
    local(async {
        let mut env = TestEnv::new().await;
        let _catalog = super::super::packages::catalog(&mut env);
        let package = super::super::packages::package_repo("rust_tools", None, "v1.0.0");
        super::super::packages::package_mirror(&mut env, &package.path().display().to_string());
        std::fs::write(env.cwd.join("Cargo.toml"), "[package]\n").unwrap();
        let clones = env.cwd.join("rust_tools.clones");
        let started = env.cwd.join("sync.started");
        install_git_wrapper(
            &mut env,
            &format!(
                "is_clone=0; is_pkg=0\nfor a in \"$@\"; do\n  case \"$a\" in clone) is_clone=1;; *rust-tools*) is_pkg=1;; esac\ndone\nif [ \"$is_clone\" = 1 ] && [ \"$is_pkg\" = 1 ]; then\n  echo clone >> {:?}\n  if [ \"$(wc -l < {:?})\" -eq 1 ]; then\n    touch {:?}\n    exec sleep 60\n  fi\nfi\nexec \"$REAL_GIT\" \"$@\"\n",
                clones.display(),
                clones.display(),
                started.display()
            ),
        );
        let mut t = start(env, true).await;
        choose_now(&mut t).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("rust selected", |s| s.contains("[x] lang.rust")).await;
        down(&mut t, 2);
        t.until("tools extras", |s| s.contains("[ ] tools.docs")).await;
        down(&mut t, 1);
        t.until("installation confirmation", |s| s.contains("Install selected extras")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("sync clone started", |_| started.exists()).await;
        t.ctrl('c');
        t.until("failed summary", |s| s.contains("Failed:")).await;
        settled(&mut t).await;
        assert_eq!(std::fs::read_to_string(&clones).unwrap_or_default().lines().count(), 1);
        let lock = std::fs::read_to_string(t._env.config_dir().join("mare-lock.json")).unwrap_or_default();
        assert!(!lock.contains("someone/rust-tools"), "{lock}");
        assert!(eval::<bool>(&t.vt.host, "local s = mare.plugins.status('rust'); return not s.defined and not s.active").await);
    })
    .await
}

#[tokio::test]
async fn dependency_extra_is_confirmed_and_reported_when_failed() {
    local(async {
        let mut env = TestEnv::new().await;
        let catalog = super::super::packages::catalog(&mut env);
        let dep_dir = catalog.path().join("plugins/dep");
        std::fs::create_dir_all(&dep_dir).unwrap();
        std::fs::write(
            dep_dir.join("mare-pkg.toml"),
            "category = \"tools\"\ndescription = \"dep\"\n[packages]\nrequired = [\"someone/dep-tools\"]\n",
        )
        .unwrap();
        std::fs::write(dep_dir.join("init.lua"), "return { name = \"dep\" }\n").unwrap();
        std::fs::write(
            catalog.path().join("plugins/rust/mare-pkg.toml"),
            "category = \"lang\"\ndescription = \"Rust\"\nextras = [\"tools.dep\"]\nconflicts = [\"lang.alt\"]\n[packages]\nrequired = [\"someone/rust-tools\"]\n[recommended]\nroot = [\"Cargo.toml\"]\n",
        )
        .unwrap();
        for args in [
            vec!["add", "-A"],
            vec!["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-qm", "dep"],
        ] {
            let out = fixture_git(catalog.path()).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        }
        let package = super::super::packages::package_repo("rust_tools", None, "v1.0.0");
        super::super::packages::package_mirror(&mut env, &package.path().display().to_string());
        env.set_var("GIT_CONFIG_COUNT", "3");
        env.set_var("GIT_CONFIG_KEY_2", "url.file:///missing-dep-tools-repository.insteadOf");
        env.set_var("GIT_CONFIG_VALUE_2", "https://github.com/someone/dep-tools.git");
        std::fs::write(env.cwd.join("Cargo.toml"), "[package]\n").unwrap();
        let mut t = start(env, false).await;
        choose_now(&mut t).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("rust selected", |s| s.contains("[x] lang.rust")).await;
        down(&mut t, 2);
        t.until("tools extras", |s| s.contains("[ ] tools.dep") || s.contains("[ ] tools.docs")).await;
        down(&mut t, 2);
        t.until("installation confirmation", |s| s.contains("Install selected extras")).await;
        let confirm = t.screen();
        assert!(
            confirm.contains("tools.dep") && confirm.contains("someone/dep-tools"),
            "confirmation must list dependency extra and its package:\n{confirm}"
        );
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("failed summary", |s| s.contains("Failed:")).await;
        let screen = t.screen();
        let failed = screen.lines().find(|line| line.contains("Failed:")).unwrap();
        assert!(failed.contains("someone/dep-tools"), "{screen}");
        assert!(!failed.contains("someone/rust-tools"), "{screen}");
    })
    .await
}
