//! Real process regressions for doctor.
use super::*;

/// `mare doctor` lists a session's half-written last entry (a crash mid-write) as a warning and a
/// damaged line in the middle as a failure (SPEC §3.6 part four).
#[test]
fn doctor_reports_torn_and_damaged_session_files() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("state/sessions/project");
    std::fs::create_dir_all(&dir).unwrap();
    let header = r#"{"type":"session","version":2,"id":"s1","cwd":"/x"}"#;
    std::fs::write(dir.join("torn.jsonl"), format!("{header}\n{{\"type\":\"mess")).unwrap();
    std::fs::write(dir.join("bad.jsonl"), format!("{header}\nnot json\n")).unwrap();
    let out = mare_cmd()
        .args(["doctor", "--json"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let report: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    let checks = report.as_array().or(report["checks"].as_array()).unwrap_or_else(|| panic!("{text}"));
    let check = |name: &str| checks.iter().find(|c| c["name"] == name).cloned();
    let torn = check("session torn writes").expect("torn tail reported");
    assert!(torn["warn"] == true && torn["detail"].as_str().unwrap().contains("torn.jsonl"), "{torn}");
    let files = check("session files").unwrap();
    assert!(files["ok"] == false && files["detail"].as_str().unwrap().contains("bad.jsonl"), "{files}");
}

/// `mare doctor` reports the session index (SPEC §6.7): an unusable file is set aside and
/// rebuilt from the session files, then it is ok, with as many rows as session files.
#[test]
fn doctor_reports_the_session_index_state() {
    let home = tempfile::tempdir().unwrap();
    let sessions = home.path().join("state/sessions");
    for id in ["s1", "s2"] {
        let dir = sessions.join("project");
        std::fs::create_dir_all(&dir).unwrap();
        let header = json!({"type":"session","version":2,"id":id,"cwd":"/x"});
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
            .output()
            .unwrap();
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

/// `mare doctor --fix` only creates missing directories and tightens permissions (SPEC §5.1).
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
        String::from_utf8_lossy(&c.output().unwrap().stdout).to_string()
    };
    let before = doctor(false);
    // the Windows wording names users, not mode bits
    let loose = if cfg!(windows) { "readable by other users" } else { "readable by group/others" };
    assert!(before.contains(loose) && before.contains("auth.json"), "{before}");
    let _ = doctor(true);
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
    std::fs::write(&session, "{\"type\":\"session\",\"version\":2,\"id\":\"s1\",\"cwd\":\"/x\"}\n").unwrap();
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
        String::from_utf8_lossy(&c.output().unwrap().stdout).to_string()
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

/// SPEC §6.6: essential actions left with no key are reported as warnings by `mare doctor`.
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
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let report: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    let checks = report["checks"].as_array().unwrap_or_else(|| panic!("{text}"));
    assert!(
        checks.iter().any(|c| c["warn"] == true && c["detail"].as_str().is_some_and(|d| d.contains("editor.submit"))),
        "doctor must warn about unbound editor.submit: {text}"
    );
}
