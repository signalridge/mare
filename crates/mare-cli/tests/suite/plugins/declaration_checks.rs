//! M7-5 / R8: plugin declaration checks as one table-driven suite against real host startup.
//! Covers:
//! 1. Unknown top-level field -> config warning naming file and field; plugin still loads.
//! 2. Same-source duplicate name -> refusal naming both files; neither loads.
//! 3. Hard inject cycle A<->B -> both refused with the cycle diagnostic; neither runs.
//! 4. Missing dependency -> PENDING with the missing service named in `mare.plugins.status` and
//!    the kernel problem list (not a load error).
//!
//! Reference: dsh `packages/extensions/cordis-host-runner/tests/composition.spec.ts:87`.
use crate::common::*;

struct DeclarationCase {
    name: &'static str,
    files: &'static [(&'static str, &'static str)],
    active_plugins: &'static [(&'static str, bool)],
    global_flags: &'static [(&'static str, bool)],
    config_warning: &'static [&'static str],
    plugin_warning: &'static [&'static str],
    no_plugin_warning_for: &'static [&'static str],
    problems: &'static [&'static [&'static str]],
    status_failure: Option<(&'static str, &'static str, &'static str)>,
}

const CASES: &[DeclarationCase] = &[
    DeclarationCase {
        name: "unknown top-level field warns and still loads",
        files: &[(
            "unknown-field.lua",
            "return { name = 'unknown-field', bogus_flag = true, apply = function() mare.g.unknown_field_ran = true end }",
        )],
        active_plugins: &[("unknown-field", true)],
        global_flags: &[("unknown_field_ran", true)],
        config_warning: &["`unknown-field`", "plugins/unknown-field.lua", "unknown field `bogus_flag`"],
        plugin_warning: &[],
        no_plugin_warning_for: &["unknown-field"],
        problems: &[],
        status_failure: None,
    },
    DeclarationCase {
        name: "same-source duplicate name refuses both definitions and names both files",
        files: &[
            ("dup-plug.lua", "return { name = 'dup-plug', apply = function() mare.g.dup_a = true end }"),
            ("dup-plug/init.lua", "return { name = 'dup-plug', apply = function() mare.g.dup_b = true end }"),
        ],
        active_plugins: &[("dup-plug", false)],
        global_flags: &[("dup_a", false), ("dup_b", false)],
        config_warning: &[],
        plugin_warning: &["`dup-plug`", "twice", "plugins/dup-plug.lua", "plugins/dup-plug"],
        no_plugin_warning_for: &[],
        problems: &[],
        status_failure: None,
    },
    DeclarationCase {
        name: "hard inject cycle refuses both members with cycle diagnostic",
        files: &[
            (
                "cyc-a.lua",
                r#"return { name = "cyc-a", provide = { "svc_x" }, inject = { "svc_y" },
  apply = function(ctx) mare.g.cyc_a = true; require("mare_lib").service(ctx, "svc_x", {}) end }"#,
            ),
            (
                "cyc-b.lua",
                r#"return { name = "cyc-b", provide = { "svc_y" }, inject = { "svc_x" },
  apply = function(ctx) mare.g.cyc_b = true; require("mare_lib").service(ctx, "svc_y", {}) end }"#,
            ),
        ],
        active_plugins: &[("cyc-a", false), ("cyc-b", false)],
        global_flags: &[("cyc_a", false), ("cyc_b", false)],
        config_warning: &[],
        plugin_warning: &[],
        no_plugin_warning_for: &[],
        problems: &[&["cyc-a", "not loaded: dependency cycle"], &["cyc-b", "not loaded: dependency cycle"]],
        status_failure: None,
    },
    DeclarationCase {
        name: "missing dependency stays PENDING and names the missing service",
        files: &[(
            "missing-dep.lua",
            "return { name = 'missing-dep', inject = { 'never_provided' }, apply = function() mare.g.missing_dep_ran = true end }",
        )],
        active_plugins: &[("missing-dep", false)],
        global_flags: &[("missing_dep_ran", false)],
        config_warning: &[],
        plugin_warning: &["`missing-dep`", "not started", "never_provided"],
        no_plugin_warning_for: &[],
        problems: &[&["plugin missing-dep not started: required service `never_provided` is not available"]],
        status_failure: Some(("missing-dep", "start", "never_provided")),
    },
];

#[tokio::test]
async fn plugin_declaration_checks_table() {
    for case in CASES {
        local(async {
            let env = TestEnv::new().await;
            let plugins_dir = env.config_dir().join("plugins");
            for (rel_path, source) in case.files {
                let path = plugins_dir.join(rel_path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, source).unwrap();
            }

            let opts = env.host().user_plugins().no_session().opts;
            let h = mare_host::Host::new(opts).await.unwrap();

            for (plugin, expected_active) in case.active_plugins {
                let actual_active: bool =
                    eval(&h, &format!("return mare.plugins.status({plugin:?}).active == true")).await;
                assert_eq!(actual_active, *expected_active, "{}: {plugin} active", case.name);
                assert_eq!(h.kernel.plugin_active(plugin), *expected_active, "{}: {plugin} kernel active", case.name);
            }

            for (flag, expected) in case.global_flags {
                let ran: bool = eval(&h, &format!("return mare.g.{flag} == true")).await;
                assert_eq!(ran, *expected, "{}: mare.g.{flag}", case.name);
            }

            if !case.config_warning.is_empty() {
                let warnings: Vec<String> = eval(&h, "return mare.config_warnings()").await;
                assert!(
                    warnings.iter().any(|w| case.config_warning.iter().all(|s| w.contains(s))),
                    "{}: expected config warning containing {:?}, got {:?}",
                    case.name,
                    case.config_warning,
                    warnings
                );
            }

            let plugin_warnings = h.plugin_warnings();
            if !case.plugin_warning.is_empty() {
                assert!(
                    plugin_warnings.iter().any(|w| case.plugin_warning.iter().all(|s| w.contains(s))),
                    "{}: expected plugin warning containing {:?}, got {:?}",
                    case.name,
                    case.plugin_warning,
                    plugin_warnings
                );
            }
            for plugin in case.no_plugin_warning_for {
                assert!(
                    !plugin_warnings.iter().any(|w| w.contains(plugin)),
                    "{}: unexpected plugin warning for {plugin}: {:?}",
                    case.name,
                    plugin_warnings
                );
            }

            let problems = h.kernel.problems();
            for expected_terms in case.problems {
                assert!(
                    problems.iter().any(|p| expected_terms.iter().all(|s| p.contains(s))),
                    "{}: expected problem containing {:?}, got {:?}",
                    case.name,
                    expected_terms,
                    problems
                );
            }

            if let Some((plugin, expected_phase, expected_err)) = case.status_failure {
                let status_json: String =
                    eval(&h, &format!("return mare.json.encode(mare.plugins.status({plugin:?}))")).await;
                let status: serde_json::Value = serde_json::from_str(&status_json).unwrap();
                assert_eq!(status["defined"], true, "{}: {status}", case.name);
                assert_eq!(status["active"], false, "{}: {status}", case.name);
                assert_eq!(status["disabled"], false, "{}: {status}", case.name);
                assert_eq!(status["failure"]["phase"], expected_phase, "{}: {status}", case.name);
                let err = status["failure"]["error"].as_str().unwrap_or("");
                assert!(
                    err.contains(expected_err),
                    "{}: expected error containing {expected_err}, got {status}",
                    case.name
                );
            }

            h.shutdown().await;
        })
        .await;
    }
}
