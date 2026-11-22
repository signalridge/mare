//! The standard test entries show security-test skips (WEB-A, terra b19a-1505 must-fix 1–2).
//!
//! A sandbox or HTTP security test that lacks a capability prints `SKIPPED[capability=…]` and
//! passes; nextest hides a passing test's output unless `.config/nextest.toml` overrides
//! `success-output` for it. This drives the real entry — `cargo nextest run` with each profile
//! the acceptance run and CI use — with the capability taken away, and requires the marker in
//! nextest's own report. The same run with the overrides stripped from the config must *not*
//! show it, so removing the overrides makes this test fail.
//!
//! It only means something under nextest. `scripts/accept.sh` requires nextest; `just test` falls
//! back to plain `cargo test -- --show-output` where nextest is not installed (terra b25-1610,
//! WEB-A-c), so the markers stay visible there too, this test's own
//! `SKIPPED[capability=nextest]` included. Under nextest (`NEXTEST=1`, set by nextest for every
//! test process) the inner runs are required.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Profiles that run the workspace tests: default (plain `cargo nextest run`) and gate (`scripts/accept.sh`, `ci.yml`).
const PROFILES: &[&str] = &["default", "gate"];

/// `(test filter, env that takes the capability away, marker the skip prints)`.
const SKIPS: &[(&str, &str, &str)] = &[
    (
        "test(=ossandbox::host_protection_tests::bwrap_refuses_relative_symlink_dotdot_mare_home_before_token)",
        "MARE_SANDBOX_BACKEND=none",
        "SKIPPED[capability=bwrap]: bwrap_refuses_relative_symlink_dotdot_mare_home_before_token",
    ),
    (
        "test(=http_serve::sec_tests::per_listener_cookie_names_do_not_collide_on_same_port)",
        "MARE_TEST_NO_SECOND_LOOPBACK=1",
        "SKIPPED[capability=second_loopback]: per_listener_cookie_names_do_not_collide_on_same_port",
    ),
];

fn workspace() -> PathBuf {
    dunce::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")).unwrap()
}

/// `cargo nextest run` of one test under `profile`, returning nextest's whole report.
fn nextest(profile: &str, filter: &str, env: &str, config: Option<&Path>) -> String {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(workspace()).args([
        "nextest",
        "run",
        "-p",
        "mare-binding",
        "--profile",
        profile,
        "--color",
        "never",
        "-E",
        filter,
    ]);
    if let Some(config) = config {
        cmd.arg("--config-file").arg(config);
    }
    // the outer nextest's variables (profile, run id, …) must not steer the inner run
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("NEXTEST") {
            cmd.env_remove(k);
        }
    }
    let (k, v) = env.split_once('=').unwrap();
    let out = cmd.env(k, v).env_remove("MARE_TEST_EXPECT_BACKEND").output().expect("cargo nextest must be installed");
    let report = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "inner nextest run failed:\n{report}");
    assert!(report.contains("1 passed"), "the inner run did not run exactly the target test:\n{report}");
    report
}

/// Whether this test process was started by nextest.
fn under_nextest() -> bool {
    std::env::var("NEXTEST").as_deref() == Ok("1")
}

#[test]
fn standard_nextest_profiles_report_security_test_skips() {
    if !under_nextest() {
        println!(
            "SKIPPED[capability=nextest]: standard_nextest_profiles_report_security_test_skips (not run by nextest)"
        );
        return;
    }
    let real = workspace().join(".config/nextest.toml");
    let text = std::fs::read_to_string(&real).unwrap();
    // the same config without its per-test overrides
    let stripped_dir = tempfile::tempdir().unwrap();
    let stripped = stripped_dir.path().join("nextest.toml");
    let kept: Vec<&str> = text
        .split("\n[")
        .filter(|section| !section.starts_with("[profile.") || !section.contains(".overrides]]"))
        .collect();
    std::fs::write(&stripped, kept.join("\n[")).unwrap();
    assert!(!kept.join("\n[").contains("success-output"), "the stripped config still has an override");

    for profile in PROFILES {
        for (filter, env, marker) in SKIPS {
            let shown = nextest(profile, filter, env, None);
            assert!(shown.contains(marker), "profile {profile}: nextest's report hides the skip ({marker}):\n{shown}");
            let hidden = nextest(profile, filter, env, Some(&stripped));
            assert!(
                !hidden.contains(marker),
                "profile {profile}: the skip shows even without the overrides, so this check proves nothing:\n{hidden}"
            );
        }
    }
}
