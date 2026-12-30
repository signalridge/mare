//! Real process regressions for doctor.
use super::*;

/// `mare doctor` lists a session's half-written last entry (a crash mid-write) as a warning and a
/// damaged line in the middle as a failure.
#[test]
fn doctor_reports_torn_and_damaged_session_files() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("state/sessions/project");
    std::fs::create_dir_all(&dir).unwrap();
    let header = r#"{"type":"session","version":3,"session_id":"s1","cwd":"/x"}"#;
    std::fs::write(dir.join("torn.jsonl"), format!("{header}\n{{\"type\":\"mess")).unwrap();
    std::fs::write(dir.join("bad.jsonl"), format!("{header}\nnot json\n")).unwrap();
    let out = mare_cmd()
        .args(["doctor", "--json"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .run_output();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let report: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    let checks = report.as_array().or(report["checks"].as_array()).unwrap_or_else(|| panic!("{text}"));
    let check = |name: &str| checks.iter().find(|c| c["name"] == name).cloned();
    let torn = check("session torn writes").expect("torn tail reported");
    assert!(torn["warn"] == true && torn["detail"].as_str().unwrap().contains("torn.jsonl"), "{torn}");
    let files = check("session files").unwrap();
    assert!(files["ok"] == false && files["detail"].as_str().unwrap().contains("bad.jsonl"), "{files}");
}

/// `mare doctor` reports the session index: an unusable file is set aside and
/// rebuilt from the session files, then it is ok, with as many rows as session files.
#[test]
fn doctor_reports_the_session_index_state() {
    let home = tempfile::tempdir().unwrap();
    let sessions = home.path().join("state/sessions");
    for id in ["s1", "s2"] {
        let dir = sessions.join("project");
        std::fs::create_dir_all(&dir).unwrap();
        let header = json!({"type":"session","version":mare_store::CURRENT_VERSION,"session_id":id,"cwd":"/x"});
        std::fs::write(dir.join(format!("{id}.jsonl")), format!("{header}\n")).unwrap();
    }
    std::fs::write(sessions.join("index.sqlite"), "not a database, just some text long enough").unwrap();
    let legacy = home.path().join("data/sessions/index.jsonl");
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::write(&legacy, "{\"id\":\"s1\",\"seq\":1}\n").unwrap();
    let index_check = || {
        let out = mare_cmd()
            .args(["doctor", "--json"])
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::null())
            .run_output();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let report: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        let checks = report.as_array().or(report["checks"].as_array()).cloned().unwrap_or_default();
        checks.into_iter().find(|c| c["name"] == "session index").unwrap_or_else(|| panic!("{text}"))
    };
    let first = index_check();
    let detail = first["detail"].as_str().unwrap();
    assert!(first["ok"] == false && first["warn"] == true && detail.starts_with("rebuilt"), "{first}");
    assert!(detail.contains("2 rows, 2 session files"), "{first}");
    assert_eq!(std::fs::read_to_string(&legacy).unwrap(), "{\"id\":\"s1\",\"seq\":1}\n");
    assert!(!legacy.with_extension("jsonl.migrated").exists());
    let second = index_check();
    assert!(second["ok"] == true && second["detail"].as_str().unwrap().starts_with("ok: 2 rows"), "{second}");
}

/// `mare doctor --fix` only creates missing directories and tightens permissions.
/// Windows: DACLs (`mare_shared::private`) — auth.json inherits a MARE_HOME open to everyone.
#[test]
fn doctor_fix_creates_directories_and_tightens_permissions() {
    let home = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    mare_shared::private::testing::open_to_everyone(home.path());
    let config = home.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let auth = config.join("auth.json");
    std::fs::write(&auth, r#"{"version":1}"#).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let doctor = |fix: bool| {
        let mut c = mare_cmd();
        c.arg("doctor").env("MARE_HOME", home.path()).current_dir(home.path()).stdin(Stdio::null());
        if fix {
            c.arg("--fix");
        }
        String::from_utf8_lossy(&c.run_output().stdout).to_string()
    };
    let before = doctor(false);
    // the Windows wording names users, not mode bits
    let loose = if cfg!(windows) { "readable by other users" } else { "readable by group/others" };
    assert!(before.contains(loose) && before.contains("auth.json"), "{before}");
    let _ = doctor(true);
    let json_fix = mare_cmd()
        .args(["doctor", "--fix", "--json"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .run_output();
    let json_fix_text = String::from_utf8_lossy(&json_fix.stdout).to_string();
    let json_fix_doc: Value = serde_json::from_str(&json_fix_text).unwrap_or_else(|e| panic!("{e}: {json_fix_text}"));
    let perm_check = json_fix_doc["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "permissions")
        .expect("permissions check in doctor --fix --json");
    assert_eq!(perm_check["ok"], true, "{perm_check}");
    assert_eq!(perm_check["detail"], "credentials and sessions are private", "{perm_check}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&auth).unwrap().permissions().mode() & 0o777, 0o600);
    }
    #[cfg(windows)]
    assert_eq!(mare_shared::private::check(&auth), Ok(()));
    let after = doctor(false);
    assert!(after.contains("credentials and sessions are private"), "{after}");
    assert!(!after.contains("directories") || !after.contains("missing:"), "{after}");
}

/// `mare doctor` and `mare doctor --fix` inspect nested `sessions/<slug>/*.jsonl` files.
#[test]
fn doctor_scans_and_fixes_nested_session_file_permissions() {
    let home = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    mare_shared::private::testing::open_to_everyone(home.path());
    let nested_dir = home.path().join("state/sessions/project-slug");
    std::fs::create_dir_all(&nested_dir).unwrap();
    let session = nested_dir.join("test.jsonl");
    std::fs::write(&session, "{\"type\":\"session\",\"version\":3,\"session_id\":\"s1\",\"cwd\":\"/x\"}\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let doctor = |fix: bool| {
        let mut c = mare_cmd();
        c.arg("doctor").env("MARE_HOME", home.path()).current_dir(home.path()).stdin(Stdio::null());
        if fix {
            c.arg("--fix");
        }
        String::from_utf8_lossy(&c.run_output().stdout).to_string()
    };
    let before = doctor(false);
    let loose = if cfg!(windows) { "readable by other users" } else { "readable by group/others" };
    assert!(before.contains(loose) && before.contains("test.jsonl"), "{before}");
    let _ = doctor(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&session).unwrap().permissions().mode() & 0o777, 0o600);
    }
    #[cfg(windows)]
    assert_eq!(mare_shared::private::check(&session), Ok(()));
    let after = doctor(false);
    assert!(after.contains("credentials and sessions are private"), "{after}");
}

/// essential actions left with no key are reported as warnings by `mare doctor`.
#[test]
fn doctor_warns_when_essential_key_has_no_binding() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("init.lua"), r#"mare.plugin("keymap-default", { enabled = false })"#).unwrap();
    let out = mare_cmd()
        .args(["doctor", "--json"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .run_output();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let report: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    let checks = report["checks"].as_array().unwrap_or_else(|| panic!("{text}"));
    assert!(
        checks.iter().any(|c| c["warn"] == true && c["detail"].as_str().is_some_and(|d| d.contains("editor.submit"))),
        "doctor must warn about unbound editor.submit: {text}"
    );
}

/// `mare doctor` must not suggest forking from a damaged session file.
#[test]
fn doctor_does_not_suggest_forking_damaged_session() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("state/sessions/project");
    std::fs::create_dir_all(&dir).unwrap();
    let header = r#"{"type":"session","version":3,"session_id":"s1","cwd":"/x"}"#;
    std::fs::write(dir.join("bad.jsonl"), format!("{header}\nnot json\n")).unwrap();
    let out = mare_cmd()
        .args(["doctor", "--json"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .run_output();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let report: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    let checks = report["checks"].as_array().unwrap_or_else(|| panic!("{text}"));
    let files = checks.iter().find(|c| c["name"] == "session files").expect("session files check");
    let detail = files["detail"].as_str().unwrap_or("");
    assert_eq!(files["ok"], false, "{files}");
    assert!(detail.contains("view read-only"), "expected read-only guidance: {detail}");
    assert!(
        !detail.to_ascii_lowercase().contains("fork"),
        "doctor must not suggest forking a damaged session: {detail}"
    );
}

/// `mare doctor` compile-checks cold modules of third-party plugins without executing them, so
/// syntax errors in modules not loaded during `apply` are caught proactively with zero side effects.
#[test]
fn doctor_preloads_third_party_cold_modules_and_reports_syntax_errors() {
    let home = tempfile::tempdir().unwrap();
    let plugin_dir = home.path().join("config/plugins/coldcheck");
    let lua_dir = plugin_dir.join("lua/coldcheck");
    std::fs::create_dir_all(&lua_dir).unwrap();
    std::fs::write(
        plugin_dir.join("init.lua"),
        r#"return {
            name = "coldcheck",
            apply = function(ctx)
                ctx:inject({ "commands" }, function(sub)
                    sub.commands:register("coldcheck", {
                        description = "lazy cold module test",
                        run = function()
                            return require("coldcheck.broken")
                        end,
                    })
                end)
            end,
        }"#,
    )
    .unwrap();
    let broken_path = lua_dir.join("broken.lua");
    std::fs::write(&broken_path, "return function( end\n").unwrap();
    std::fs::write(lua_dir.join("healthy.lua"), "return { ok = true }\n").unwrap();
    let sentinel_path = home.path().join("cold-side-effect.marker");
    std::fs::write(
        lua_dir.join("side_effect.lua"),
        format!(
            "local f = io.open({:?}, 'w'); if f then f:write('ran'); f:close() end\nerror('cold module body must not execute during doctor')\n",
            sentinel_path.display().to_string()
        ),
    )
    .unwrap();

    let run_doctor = || {
        let out = mare_cmd()
            .args(["doctor", "--json"])
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::null())
            .run_output();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let report: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        (out.status.success(), report, text)
    };

    let (ok_before, report_before, text_before) = run_doctor();
    let checks_before = report_before["checks"].as_array().unwrap_or_else(|| panic!("{text_before}"));
    let broken_check = checks_before
        .iter()
        .find(|c| {
            c["name"] == "plugin module"
                && c["ok"] == false
                && c["warn"].is_null()
                && c["detail"].as_str().is_some_and(|d| d.contains("coldcheck") && d.contains("coldcheck.broken"))
        })
        .unwrap_or_else(|| panic!("expected failing plugin module check for coldcheck.broken:\n{text_before}"));
    assert_eq!(broken_check["ok"], false, "{broken_check}");
    assert!(!ok_before, "doctor must exit non-zero when a cold module fails to load");
    assert!(
        !checks_before.iter().any(|c| c["name"] == "plugin module"
            && c["detail"]
                .as_str()
                .is_some_and(|d| d.contains("coldcheck.healthy") || d.contains("coldcheck.side_effect"))),
        "valid cold modules (even with top-level error/side effects) must not execute or fail:\n{text_before}"
    );
    assert!(
        !sentinel_path.exists(),
        "doctor precheck must be compile-only and never execute cold module top-level code"
    );

    // Fixing the syntax error makes the plugin modules check pass.
    std::fs::write(&broken_path, "return { fixed = true }\n").unwrap();
    let (_ok_after, report_after, text_after) = run_doctor();
    assert!(!sentinel_path.exists(), "doctor precheck must remain compile-only after syntax errors are fixed");
    let checks_after = report_after["checks"].as_array().unwrap_or_else(|| panic!("{text_after}"));
    let summary = checks_after
        .iter()
        .find(|c| c["name"] == "plugin modules")
        .unwrap_or_else(|| panic!("expected plugin modules summary check:\n{text_after}"));
    assert_eq!(summary["ok"], true, "{summary}");
    assert!(
        !checks_after.iter().any(|c| c["name"] == "plugin module" && c["ok"] == false),
        "expected no failing plugin module checks after fix:\n{text_after}"
    );
}

/// `mare doctor` fails the permissions check when a sessions directory cannot be scanned instead
/// of silently reporting OK.
#[cfg(unix)]
#[test]
fn doctor_fails_permissions_check_when_session_dir_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;

    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    struct RestoreMode(std::path::PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    let home = tempfile::tempdir().unwrap();
    for rel in ["config", "state", "data", "state/sessions", "state/logs"] {
        let p = home.path().join(rel);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let locked = home.path().join("state/sessions/locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let _restore = RestoreMode(locked.clone());

    let out = mare_cmd()
        .args(["doctor", "--json"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .run_output();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let report: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    let checks = report["checks"].as_array().unwrap_or_else(|| panic!("{text}"));
    let perm = checks.iter().find(|c| c["name"] == "permissions").expect("permissions check");
    assert_eq!(perm["ok"], false, "unreadable session subdir must fail permissions check: {perm}");
    assert!(
        perm["detail"].as_str().is_some_and(|d| d.contains("locked")),
        "permissions detail should name unreadable subdir: {perm}"
    );
    assert!(!out.status.success(), "doctor must exit non-zero when permissions check cannot run");
}

/// Issue #875 & #901: fresh `MARE_HOME` after `mare -p` treats missing lazy dirs (`log/`, `cache/luac/`)
/// as non-fatal `directories` warning (exit 0), and healthy `session index` has no stale `warn: true`.
#[test]
fn doctor_treats_missing_lazy_dirs_as_warning_and_healthy_session_index_unwarned() {
    let home = tempfile::tempdir().unwrap();
    let run = mare_cmd()
        .args(["-p", "--model", "faux/echo", "--yolo", "hi"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .run_output();
    assert!(run.status.success(), "stderr={}", String::from_utf8_lossy(&run.stderr));

    let doc = mare_cmd().args(["doctor", "--json"]).env("MARE_HOME", home.path()).run_output();
    let text = String::from_utf8_lossy(&doc.stdout);
    let report: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("invalid JSON ({e}): {text}"));
    let checks = report["checks"].as_array().unwrap();
    let dirs = checks.iter().find(|c| c["name"] == "directories").expect("directories check");
    assert_eq!(dirs["ok"], false, "lazy dirs missing should mark ok=false: {dirs}");
    assert_eq!(dirs["warn"], true, "missing directories must be non-fatal warn=true: {dirs}");

    let hard_failures: Vec<&str> =
        checks.iter().filter(|c| c["ok"] == false && c["warn"] != true).filter_map(|c| c["name"].as_str()).collect();
    assert_eq!(
        hard_failures,
        vec!["credential sources"],
        "missing lazy dirs must not count as a fatal doctor failure: {checks:?}"
    );

    let idx = checks.iter().find(|c| c["name"] == "session index").expect("session index check");
    assert_eq!(idx["ok"], true, "{idx}");
    assert!(idx["warn"].is_null() || idx["warn"] == false, "healthy session index must not warn: {idx}");

    // When `session index` has `ok == false` (e.g. unindexed headerless session file), doctor
    // reports it with `warn: true` (`!` mark) rather than a hard error (`✗`).
    let bad_dir = home.path().join("state/sessions/proj");
    std::fs::create_dir_all(&bad_dir).unwrap();
    std::fs::write(bad_dir.join("noheader.jsonl"), "not a valid header\n").unwrap();

    let doc_warn_json = mare_cmd().args(["doctor", "--json"]).env("MARE_HOME", home.path()).run_output();
    let warn_report: Value = serde_json::from_slice(&doc_warn_json.stdout).unwrap();
    let idx_warn = warn_report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "session index")
        .expect("session index check");
    assert_eq!(idx_warn["ok"], false, "{idx_warn}");
    assert_eq!(idx_warn["warn"], true, "unhealthy session index must mark warn=true: {idx_warn}");

    let doc_warn_plain = mare_cmd().args(["doctor"]).env("MARE_HOME", home.path()).run_output();
    let plain_out = String::from_utf8_lossy(&doc_warn_plain.stdout);
    let idx_line = plain_out.lines().find(|l| l.contains("session index")).unwrap_or("");
    assert!(idx_line.starts_with('!'), "expected `!` warning mark for session index line, got: {idx_line:?}");
}

/// `mare doctor` warns (without failing) when a subagent type lists skills that are not in the
/// loaded skills catalog, and omits the warning when every listed skill is loaded.
#[test]
fn doctor_warns_on_missing_subagent_type_skills() {
    let home = tempfile::tempdir().unwrap();
    let skill_dir = home.path().join("config/skills/alpha");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), "---\nname: alpha\ndescription: the alpha skill\n---\nbody\n").unwrap();
    let agents_dir = home.path().join("config/agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::write(
        agents_dir.join("writer.md"),
        "---\ndescription: writer\nskills: [alpha, missing-skill]\n---\nwriter body\n",
    )
    .unwrap();

    let run_doctor = || {
        let out = mare_cmd()
            .args(["doctor", "--json"])
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::null())
            .run_output();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let report: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        report["checks"]
            .as_array()
            .unwrap_or_else(|| panic!("{text}"))
            .iter()
            .find(|c| c["name"] == "subagent skills")
            .cloned()
    };

    let warn_check = run_doctor().expect("missing subagent skill should produce a doctor check");
    assert_eq!(warn_check["ok"], false, "{warn_check}");
    assert_eq!(warn_check["warn"], true, "{warn_check}");
    let detail = warn_check["detail"].as_str().unwrap_or("");
    assert!(detail.contains("writer: missing-skill"), "{warn_check}");
    assert!(!detail.contains("alpha"), "installed skill must not be flagged: {warn_check}");

    std::fs::write(agents_dir.join("writer.md"), "---\ndescription: writer\nskills: [alpha]\n---\nwriter body\n")
        .unwrap();
    assert!(run_doctor().is_none(), "no warning expected when every listed skill is loaded");
}
