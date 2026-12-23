//! Unit tests for `reload.rs`.

use super::*;
use crate::HostOptions;
use serde_json::json;

#[tokio::test]
async fn reload_config_retains_pending_when_added_slot_start_fails() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-reload-slot-test-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            let cfg_dir = dir.0.join("config");
            std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
            std::fs::write(
                cfg_dir.join("plugins/coldplug.lua"),
                r#"return {
                        name = "coldplug",
                        config_schema = {
                            mode = { type = "string", default = "ok", desc = "reloads plugin" },
                        },
                        apply = function(_, cfg)
                            if cfg.mode == "boom" then error("slot start boom") end
                        end,
                    }"#,
            )
            .unwrap();
            std::fs::write(
                cfg_dir.join("init.lua"),
                "mare.setup { model = 'faux/echo', plugins = { coldplug = { enabled = false } } }\n",
            )
            .unwrap();
            let prev_home = std::env::var_os("MARE_HOME");
            unsafe { std::env::set_var("MARE_HOME", &dir.0) };

            let host = Host::new(HostOptions {
                cwd: dir.0.clone(),
                mode: mare_plugin::Mode::Print,
                config: json!({}),
                load_init: true,
                project_trusted: false,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            })
            .await
            .unwrap();

            // Simulate unresolved pending reload for `coldplug` while slot is added with `mode = "boom"`.
            host.pending_option_reloads.borrow_mut().record_commit(
                &["coldplug".to_string()],
                &[],
                &[],
            );
            host.pending_option_reloads.borrow_mut().mark_failed("coldplug");

            std::fs::write(
                cfg_dir.join("init.lua"),
                "mare.setup { model = 'faux/echo', plugins = { coldplug = { enabled = true, mode = 'boom' } } }\n",
            )
            .unwrap();
            let report = host.reload_config().await.unwrap();
            let reloaded_list = report["reloaded"].as_array().cloned().unwrap_or_default();
            assert!(
                !reloaded_list.contains(&json!("coldplug")),
                "failed added slot start must NOT appear in reloaded: {report:?}"
            );
            assert!(
                !report["failures"].as_array().map(|a| a.is_empty()).unwrap_or(true),
                "failed added slot start must surface failure notice: {report:?}"
            );
            let pending_after_fail = host.pending_option_reloads.borrow().snapshot_pending();
            assert!(
                pending_after_fail.contains("coldplug"),
                "failed added slot start must NOT clear PendingReloads (report={report:?}, pending={pending_after_fail:?})"
            );

            // Fixing `mode = "ok"` and reloading must now apply `coldplug` cleanly and clear `PendingReloads`.
            std::fs::write(
                cfg_dir.join("init.lua"),
                "mare.setup { model = 'faux/echo', plugins = { coldplug = { enabled = true, mode = 'ok' } } }\n",
            )
            .unwrap();
            let ok_report = host.reload_config().await.unwrap();
            assert_eq!(ok_report["failures"], json!([]), "expected clean recovery reload: {ok_report:?}");
            assert!(
                !host.pending_option_reloads.borrow().snapshot_pending().contains("coldplug"),
                "clean reload must clear PendingReloads"
            );

            host.shutdown().await;
            match prev_home {
                Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                None => unsafe { std::env::remove_var("MARE_HOME") },
            }
        })
        .await;
}

#[tokio::test]
async fn reload_config_retains_pending_when_row_is_kept() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-reload-kept-test-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            let cfg_dir = dir.0.join("config");
            std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
            std::fs::write(
                cfg_dir.join("plugins/coldplug.lua"),
                r#"return {
                        name = "coldplug",
                        config_schema = {
                            mode = { type = "string", default = "ok", desc = "reloads plugin" },
                        },
                        apply = function()
                            mare._kept_test_applies = (mare._kept_test_applies or 0) + 1
                        end,
                    }"#,
            )
            .unwrap();
            std::fs::write(cfg_dir.join("init.lua"), "mare.setup { model = 'faux/echo' }\n").unwrap();
            let prev_home = std::env::var_os("MARE_HOME");
            unsafe { std::env::set_var("MARE_HOME", &dir.0) };

            let host = Host::new(HostOptions {
                cwd: dir.0.clone(),
                mode: mare_plugin::Mode::Print,
                config: json!({}),
                load_init: true,
                project_trusted: false,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            })
            .await
            .unwrap();

            let applies_before: i64 = host.lua().load("return mare._kept_test_applies or 0").eval().unwrap();
            host.pending_option_reloads.borrow_mut().record_commit(&["coldplug".to_string()], &[], &[]);
            host.pending_option_reloads.borrow_mut().mark_failed("coldplug");
            host.reload_pending.borrow_mut().insert("coldplug".to_string());

            let report = host.reload_config().await.unwrap();
            assert_eq!(report["failures"], json!([]), "{report:?}");
            let applies_after: i64 = host.lua().load("return mare._kept_test_applies or 0").eval().unwrap();
            assert_eq!(applies_after, applies_before, "unchanged row must be kept without re-applying");
            assert!(
                host.pending_option_reloads.borrow().snapshot_pending().contains("coldplug"),
                "kept row in apply_rows_report must NOT clear PendingReloads"
            );

            host.shutdown().await;
            match prev_home {
                Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                None => unsafe { std::env::remove_var("MARE_HOME") },
            }
        })
        .await;
}

#[tokio::test]
async fn reload_all_clears_pending_when_failed_plugin_recovers_into_started() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-reload-all-started-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            let cfg_dir = dir.0.join("config");
            std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
            std::fs::write(
                cfg_dir.join("plugins/coldplug.lua"),
                r#"return {
                        name = "coldplug",
                        config_schema = {
                            mode = { type = "string", default = "ok", desc = "reloads plugin" },
                        },
                        apply = function(_, cfg)
                            if cfg.mode == "boom" then error("initial start boom") end
                        end,
                    }"#,
            )
            .unwrap();
            std::fs::write(
                cfg_dir.join("init.lua"),
                "mare.setup { model = 'faux/echo', plugins = { coldplug = { enabled = true, mode = 'boom' } } }\n",
            )
            .unwrap();
            let prev_home = std::env::var_os("MARE_HOME");
            unsafe { std::env::set_var("MARE_HOME", &dir.0) };

            let host = Host::new(HostOptions {
                cwd: dir.0.clone(),
                mode: mare_plugin::Mode::Print,
                config: json!({}),
                load_init: true,
                project_trusted: false,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            })
            .await
            .unwrap();

            host.pending_option_reloads.borrow_mut().record_commit(&["coldplug".to_string()], &[], &[]);
            host.pending_option_reloads.borrow_mut().mark_failed("coldplug");

            // Recovery puts `coldplug` into `report.started` (`FAILED -> ACTIVE` first apply), NOT `applied`.
            std::fs::write(
                cfg_dir.join("init.lua"),
                "mare.setup { model = 'faux/echo', plugins = { coldplug = { enabled = true, mode = 'ok' } } }\n",
            )
            .unwrap();
            let full_report = host.reload_all().await.unwrap();
            assert_eq!(full_report["notices"], json!([]), "{full_report:?}");
            assert!(
                !host.pending_option_reloads.borrow().snapshot_pending().contains("coldplug"),
                "full reload recovering FAILED -> ACTIVE via report.started must clear PendingReloads"
            );

            host.shutdown().await;
            match prev_home {
                Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                None => unsafe { std::env::remove_var("MARE_HOME") },
            }
        })
        .await;
}

#[tokio::test]
async fn reload_config_restored_old_definition_excluded_from_reloaded_and_kept_pending() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-reload-restored-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            let cfg_dir = dir.0.join("config");
            std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
            std::fs::write(
                cfg_dir.join("plugins/coldplug.lua"),
                r#"return {
                        name = "coldplug",
                        config_schema = {
                            mode = { type = "string", default = "ok", desc = "reloads plugin" },
                        },
                        apply = function()
                            mare._restored_v1_applies = (mare._restored_v1_applies or 0) + 1
                        end,
                    }"#,
            )
            .unwrap();
            std::fs::write(
                cfg_dir.join("init.lua"),
                "mare.setup { model = 'faux/echo', plugins = { coldplug = { mode = 'ok' } } }\n",
            )
            .unwrap();
            let prev_home = std::env::var_os("MARE_HOME");
            unsafe { std::env::set_var("MARE_HOME", &dir.0) };

            let host = Host::new(HostOptions {
                cwd: dir.0.clone(),
                mode: mare_plugin::Mode::Print,
                config: json!({}),
                load_init: true,
                project_trusted: false,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            })
            .await
            .unwrap();

            host.pending_option_reloads.borrow_mut().record_commit(&["coldplug".to_string()], &[], &[]);
            host.pending_option_reloads.borrow_mut().mark_failed("coldplug");

            // Replace `coldplug.lua` with a failing new definition so `apply_rows_report()`
            // restores old v1 into `ACTIVE` (Kernel includes it in `report.applied` AND
            // `report.restored`). Public `reloaded` must exclude it and keep it pending.
            std::fs::write(
                cfg_dir.join("plugins/coldplug.lua"),
                r#"return {
                        name = "coldplug",
                        config_schema = {
                            mode = { type = "string", default = "ok", desc = "reloads plugin" },
                        },
                        apply = function()
                            error("new definition v2 apply boom")
                        end,
                    }"#,
            )
            .unwrap();
            std::fs::write(
                cfg_dir.join("init.lua"),
                "mare.setup { model = 'faux/echo', plugins = { coldplug = { mode = 'next' } } }\n",
            )
            .unwrap();
            let fail_report = host.reload_config().await.unwrap();
            let reloaded_list = fail_report["reloaded"].as_array().cloned().unwrap_or_default();
            assert!(
                !fail_report["failures"].as_array().map(|a| a.is_empty()).unwrap_or(true),
                "expected v2 failure notice: {fail_report:?}"
            );
            assert!(
                !reloaded_list.contains(&json!("coldplug")),
                "restored old definition must NOT be advertised in public reloaded: {fail_report:?}"
            );
            assert!(
                host.pending_option_reloads.borrow().snapshot_pending().contains("coldplug"),
                "restored old definition must retain PendingReloads"
            );

            // Fix `coldplug.lua` cleanly: reload_config now settles and advertises `coldplug` in `reloaded`.
            std::fs::write(
                cfg_dir.join("plugins/coldplug.lua"),
                r#"return {
                        name = "coldplug",
                        config_schema = {
                            mode = { type = "string", default = "ok", desc = "reloads plugin" },
                        },
                        apply = function()
                            mare._restored_v3_applies = (mare._restored_v3_applies or 0) + 1
                        end,
                    }"#,
            )
            .unwrap();
            let ok_report = host.reload_config().await.unwrap();
            assert_eq!(ok_report["failures"], json!([]), "{ok_report:?}");
            assert!(
                ok_report["reloaded"].as_array().cloned().unwrap_or_default().contains(&json!("coldplug")),
                "clean v3 recovery must report coldplug in reloaded: {ok_report:?}"
            );
            assert!(
                !host.pending_option_reloads.borrow().snapshot_pending().contains("coldplug"),
                "clean v3 recovery must clear PendingReloads"
            );

            host.shutdown().await;
            match prev_home {
                Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                None => unsafe { std::env::remove_var("MARE_HOME") },
            }
        })
        .await;
}

#[tokio::test]
async fn reload_config_pending_kept_plugin_is_publicly_reloaded_when_not_option_pending() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-reload-kept-pending-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            let cfg_dir = dir.0.join("config");
            std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
            std::fs::write(
                cfg_dir.join("plugins/probe2.lua"),
                r#"return {
                        name = "probe2",
                        config_schema = { n = { type = "integer", default = 1 } },
                        apply = function() end,
                    }"#,
            )
            .unwrap();
            std::fs::write(
                cfg_dir.join("init.lua"),
                "mare.setup { model = 'faux/echo', plugins = { probe2 = { n = 1 } } }\n",
            )
            .unwrap();
            let prev_home = std::env::var_os("MARE_HOME");
            unsafe { std::env::set_var("MARE_HOME", &dir.0) };

            let host = Host::new(HostOptions {
                cwd: dir.0.clone(),
                mode: mare_plugin::Mode::Print,
                config: json!({}),
                load_init: true,
                project_trusted: false,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            })
            .await
            .unwrap();

            // Simulate a previously cancelled `reload_config()` where `probe2` had already been
            // applied in Kernel (so `apply_rows_report()` now classifies it in `report.kept`),
            // while `host.reload_pending` still holds `"probe2"` and `pending_option_reloads` does not.
            host.reload_pending.borrow_mut().insert("probe2".to_string());
            let report = host.reload_config().await.unwrap();
            assert_eq!(report["failures"], json!([]), "{report:?}");
            assert!(
                report["reloaded"].as_array().cloned().unwrap_or_default().contains(&json!("probe2")),
                "cancelled-retry kept plugin not in pending_option_reloads must appear in reloaded: {report:?}"
            );

            host.shutdown().await;
            match prev_home {
                Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                None => unsafe { std::env::remove_var("MARE_HOME") },
            }
        })
        .await;
}

#[test]
fn settled_predicate_handles_failed_kept_restored_disabled_and_started_cases() {
    let base_report = || mare_kernel::ReloadReport {
        applied: vec![],
        started: vec![],
        failures: vec![],
        failed_plugins: vec![],
        restored: vec![],
        kept: vec![],
        pending: vec![],
    };

    // Failed: failed_plugins or external has_failure prevents settling even if started/applied.
    let mut r_failed = base_report();
    r_failed.failed_plugins.push("p".into());
    r_failed.started.push("p".into());
    assert!(!is_plugin_settled(
        "p",
        &SettledContext {
            report: &r_failed,
            has_failure: false,
            has_definition: true,
            extra_settled: false,
            disabled_inactive: false,
        }
    ));
    assert!(!is_plugin_settled(
        "p",
        &SettledContext {
            report: &base_report(),
            has_failure: true,
            has_definition: false,
            extra_settled: true,
            disabled_inactive: true,
        }
    ));

    // Kept: report.kept prevents settling even when applied, though is_plugin_settled_base stays true.
    let mut r_kept = base_report();
    r_kept.kept.push("p".into());
    r_kept.applied.push("p".into());
    assert!(is_plugin_settled_base("p", &r_kept, false));
    assert!(!is_plugin_settled(
        "p",
        &SettledContext {
            report: &r_kept,
            has_failure: false,
            has_definition: true,
            extra_settled: false,
            disabled_inactive: false,
        }
    ));

    // Restored: blocks both base and settled even if Kernel also put it in applied.
    let mut r_restored = base_report();
    r_restored.restored.push("p".into());
    r_restored.applied.push("p".into());
    assert!(!is_plugin_settled_base("p", &r_restored, false));
    assert!(!is_plugin_settled(
        "p",
        &SettledContext {
            report: &r_restored,
            has_failure: false,
            has_definition: true,
            extra_settled: false,
            disabled_inactive: false,
        }
    ));

    // Disabled: settles when disabled and inactive, does not settle if still active without apply.
    let r_empty = base_report();
    assert!(is_plugin_settled(
        "p",
        &SettledContext {
            report: &r_empty,
            has_failure: false,
            has_definition: true,
            extra_settled: false,
            disabled_inactive: true,
        }
    ));
    assert!(!is_plugin_settled(
        "p",
        &SettledContext {
            report: &r_empty,
            has_failure: false,
            has_definition: true,
            extra_settled: false,
            disabled_inactive: false,
        }
    ));

    // Started: settles when report.started contains the plugin without failures.
    let mut r_started = base_report();
    r_started.started.push("p".into());
    assert!(is_plugin_settled(
        "p",
        &SettledContext {
            report: &r_started,
            has_failure: false,
            has_definition: true,
            extra_settled: false,
            disabled_inactive: false,
        }
    ));

    // Disabled config helper checks plugins.<name>.enabled == false.
    let cfg = serde_json::json!({ "plugins": { "off": { "enabled": false }, "on": { "enabled": true } } });
    assert!(is_plugin_disabled(&cfg, "off"));
    assert!(!is_plugin_disabled(&cfg, "on"));
    assert!(!is_plugin_disabled(&cfg, "missing"));
}
