//! Unit tests for `config/options.rs`.

use super::*;
use crate::{Host, HostOptions};

#[tokio::test]
async fn mixed_batch_reload_failure_keeps_committed_keys_and_reports_reload_failed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-test-{}", std::process::id())));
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
                            if cfg.mode == "boom" then error("rejected in apply") end
                        end,
                    }"#,
            )
            .unwrap();
            let prev_home = std::env::var_os("MARE_HOME");
            // SAFETY: single-threaded LocalSet test restoring MARE_HOME on drop.
            unsafe { std::env::set_var("MARE_HOME", &dir.0) };
            let host = Host::new(HostOptions {
                cwd: dir.0.clone(),
                mode: mare_plugin::Mode::Print,
                config: json!({ "model": "faux/echo", "border": "rounded" }),
                load_init: false,
                project_trusted: false,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            })
            .await
            .unwrap();

            let lua = host.lua();
            let model_calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
            let calls_ref = model_calls.clone();
            let values: Map<String, J> = serde_json::from_value(json!({
                "model": "faux/echo2",
                "border": "thick",
                "plugins.coldplug.mode": "boom",
            }))
            .unwrap();

            let err = set_with_service_caller(
                &host.kernel,
                &values,
                false,
                move |_service, _method, _value| {
                    let n = calls_ref.get() + 1;
                    calls_ref.set(n);
                    async move { Ok(()) }
                },
                |e: &anyhow::Error| e.to_string(),
            )
            .await
            .err()
            .expect("post-commit reload failure must return Err");

            match err {
                SetError::ReloadFailed { data, .. } => {
                    assert_eq!(
                        *data,
                        ReloadFailedData { kind: "reload_failed", committed: true, plugins: vec!["coldplug".into()] }
                    );
                }
                SetError::InvalidArguments { message, .. } => panic!("unexpected InvalidArguments: {message}"),
                SetError::Internal(e) => panic!("unexpected error: {e:#}"),
                SetError::Service { error, .. } => panic!("unexpected error: {error:#}"),
            }

            // Without rollback: `model` was called once, `border` stays `thick`, and `coldplug.mode` stays `boom`.
            assert_eq!(model_calls.get(), 1);
            assert_eq!(lua.load("return mare.o.border").eval::<String>().unwrap(), "thick");
            assert_eq!(host.kernel.config()["plugins"]["coldplug"]["mode"], "boom");

            host.shutdown().await;
            match prev_home {
                Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                None => unsafe { std::env::remove_var("MARE_HOME") },
            }
        })
        .await;
}

#[tokio::test]
async fn apply_refusal_sanitizes_secrets_and_reports_unapplied_keys_without_rollback() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-precommit-test-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            let cfg_dir = dir.0.join("config");
            std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
            std::fs::write(
                cfg_dir.join("plugins/coldplug.lua"),
                r#"return {
                        name = "coldplug",
                        config_schema = {
                            opaque_handle = { type = "string", sensitive = true, desc = "opaque" },
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if ev.name == "plugins.coldplug.live_flag" and ev.value == false then
                                    error("coldplug owner refused")
                                end
                            end)
                        end,
                    }"#,
            )
            .unwrap();
            std::fs::write(cfg_dir.join("init.lua"), "mare.setup { model = 'faux/echo', border = 'rounded' }\n")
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

            // 1. Service refusal passes `SetError::Service` without calling later writers or rolling back `model`.
            let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
            let calls_ref = calls.clone();
            let values: Map<String, J> = serde_json::from_value(json!({
                "model": "faux/echo2",
                "effort": "high",
                "border": "thick",
            }))
            .unwrap();
            let svc_err = set_with_service_caller(
                &host.kernel,
                &values,
                false,
                move |_service, _method, _value| {
                    let n = calls_ref.get() + 1;
                    calls_ref.set(n);
                    async move { if n == 1 { Ok(()) } else { Err(anyhow::anyhow!("effort rejected")) } }
                },
                |e: &anyhow::Error| e.to_string(),
            )
            .await
            .err()
            .expect("service refusal must return Err");
            assert!(matches!(svc_err, SetError::Service { .. }));
            assert_eq!(calls.get(), 2, "must not call service again to roll back");
            assert_eq!(host.lua().load("return mare.o.border").eval::<String>().unwrap(), "rounded");

            // 2. Owner refusal keeps earlier applied keys and reports the unapplied plugin key.
            let secret = "precommit-svc-sentinel-91";
            let calls2 = std::rc::Rc::new(std::cell::Cell::new(0usize));
            let calls2_ref = calls2.clone();
            let owner_values: Map<String, J> = serde_json::from_value(json!({
                "model": "faux/echo2",
                "border": "thick",
                "plugins.coldplug.live_flag": false,
                "plugins.coldplug.opaque_handle": secret,
            }))
            .unwrap();
            let owner_err = set_with_service_caller(
                &host.kernel,
                &owner_values,
                false,
                move |_service, _method, _value| {
                    let n = calls2_ref.get() + 1;
                    calls2_ref.set(n);
                    async move { Ok(()) }
                },
                |e: &anyhow::Error| e.to_string(),
            )
            .await
            .err()
            .expect("owner refusal must return Err");
            match owner_err {
                SetError::InvalidArguments { message: msg, committed } => {
                    assert!(!msg.contains(secret), "{msg}");
                    assert!(msg.contains("coldplug owner refused"), "{msg}");
                    assert!(msg.contains("did not apply: plugins.coldplug.live_flag"), "{msg}");
                    assert_eq!(committed.get("model"), Some(&json!("faux/echo2")));
                    assert_eq!(committed.get("border"), Some(&json!("thick")));
                    assert!(!committed.contains_key("plugins.coldplug.live_flag"));
                }
                SetError::ReloadFailed { message, .. } => {
                    panic!("expected InvalidArguments, got ReloadFailed: {message}")
                }
                SetError::Internal(e) => panic!("unexpected error: {e:#}"),
                SetError::Service { error, .. } => panic!("unexpected error: {error:#}"),
            }
            assert_eq!(calls2.get(), 1, "model must not be rolled back");
            assert_eq!(host.lua().load("return mare.o.border").eval::<String>().unwrap(), "thick");

            host.shutdown().await;
            match prev_home {
                Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                None => unsafe { std::env::remove_var("MARE_HOME") },
            }
        })
        .await;
}

#[tokio::test]
async fn numeric_runtime_options_validate_integers_and_non_negative_bounds() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-num-test-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            std::fs::create_dir_all(dir.0.join("config")).unwrap();
            let prev_home = std::env::var_os("MARE_HOME");
            unsafe { std::env::set_var("MARE_HOME", &dir.0) };

            let host = Host::new(HostOptions {
                cwd: dir.0.clone(),
                mode: mare_plugin::Mode::Print,
                config: json!({ "model": "faux/echo" }),
                load_init: false,
                project_trusted: false,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            })
            .await
            .unwrap();

            let check = |key: &str, val: J| {
                let mut values = Map::new();
                values.insert(key.to_owned(), val);
                let k = host.kernel.clone();
                async move {
                    set_with_service_caller(
                        &k,
                        &values,
                        true,
                        |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                        |e| e.to_string(),
                    )
                    .await
                }
            };

            for startup_only_key in ["watchdog_ms", "lua_memory_mb"] {
                assert!(check(startup_only_key, json!(0)).await.is_err(), "{startup_only_key} must reject runtime set");
                assert!(
                    check(startup_only_key, json!(128)).await.is_err(),
                    "{startup_only_key} must reject runtime set"
                );
            }
            for int_key in ["policy_timeout_ms", "shutdown_grace_ms", "stall_ms", "slow_callback_table_rows"] {
                assert!(check(int_key, json!(-1)).await.is_err(), "{int_key} must reject -1");
                assert!(check(int_key, json!(1.5)).await.is_err(), "{int_key} must reject fractional 1.5");
                assert!(check(int_key, json!(1000.0)).await.is_err(), "{int_key} must reject float 1000.0");
                assert!(check(int_key, json!(1e20)).await.is_err(), "{int_key} must reject huge float 1e20");
                assert!(check(int_key, json!(1e30)).await.is_err(), "{int_key} must reject huge float 1e30");
                assert!(check(int_key, json!(0)).await.is_ok(), "{int_key} must accept 0");
                assert!(check(int_key, json!(i64::MAX)).await.is_ok(), "{int_key} must accept i64::MAX");
            }
            for num_key in ["slow_callback_ms", "slow_callback_record_ms"] {
                assert!(check(num_key, json!(-1)).await.is_err(), "{num_key} must reject -1");
                assert!(check(num_key, json!(0)).await.is_ok(), "{num_key} must accept 0");
                assert!(check(num_key, json!(12.5)).await.is_ok(), "{num_key} must accept fractional 12.5");
                assert!(check(num_key, json!(1e30)).await.is_ok(), "{num_key} must not have an arbitrary cap");
            }

            // Runtime consumers consume accepted integers without silent fallback/disable.
            let mut set_vals = Map::new();
            set_vals.insert("stall_ms".into(), json!(0));
            set_vals.insert("shutdown_grace_ms".into(), json!(2500));
            assert!(
                set_with_service_caller(
                    &host.kernel,
                    &set_vals,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
                .is_ok()
            );
            assert_eq!(host.kernel.stall_threshold(), None, "stall_ms=0 disables stall threshold");
            assert_eq!(host.shutdown_grace(), std::time::Duration::from_millis(2500));

            let mut max_vals = Map::new();
            max_vals.insert("stall_ms".into(), json!(i64::MAX));
            assert!(
                set_with_service_caller(
                    &host.kernel,
                    &max_vals,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
                .is_ok()
            );
            assert_eq!(
                host.kernel.stall_threshold(),
                Some(std::time::Duration::from_millis(i64::MAX as u64)),
                "stall_ms=i64::MAX must remain enabled"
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
async fn refused_batch_preserves_option_provenance_runtime_base_and_change_notifications() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-prov-test-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            let cfg_dir = dir.0.join("config");
            std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
            std::fs::write(
                cfg_dir.join("plugins/coldplug.lua"),
                r#"return {
                        name = "coldplug",
                        config_schema = {
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if ev.name == "plugins.coldplug.live_flag" and ev.value == false and not ev.restore then
                                    error("coldplug owner refused")
                                end
                            end)
                        end,
                    }"#,
            )
            .unwrap();
            std::fs::write(
                cfg_dir.join("init.lua"),
                "mare.setup { model = 'faux/echo', border = 'rounded', plugins = { timeout = 120 } }\n",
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

            let (_h, mut ev_cursor) = host.kernel.open_headless_cursor(std::sync::Arc::new(|name| {
                (name == "option/changed").then_some(mare_kernel::HeadlessSelection { required: true, selected: true })
            }));

            let lua = host.lua();
            let prior_border_src: String = lua.load("return mare.config_sources().border.layer").eval().unwrap();
            let prior_timeout_src: String =
                lua.load("return mare.config_sources()['plugins.timeout'].layer").eval().unwrap();
            assert_eq!(prior_border_src, "user");
            assert_eq!(prior_timeout_src, "user");
            assert!(
                lua.load("return mare.config_sources().policy_timeout_ms == nil").eval::<bool>().unwrap(),
                "policy_timeout_ms starts at default without source entry"
            );
            let prior_kernel_timeout = host.kernel.config().get("policy_timeout_ms").cloned();

            // Schema-invalid batch writing generic + manager + plugin options writes nothing and emits no events.
            let bad_values: Map<String, J> = serde_json::from_value(json!({
                "border": "thick",
                "policy_timeout_ms": -5,
                "plugins.timeout": 60,
                "plugins.coldplug.live_flag": false,
            }))
            .unwrap();
            let err = set_with_service_caller(
                &host.kernel,
                &bad_values,
                false,
                |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                |e| e.to_string(),
            )
            .await
            .err()
            .expect("invalid batch must fail");
            match err {
                SetError::InvalidArguments { .. } => {}
                SetError::ReloadFailed { message, .. } => panic!("unexpected ReloadFailed: {message}"),
                SetError::Internal(e) => panic!("unexpected error: {e:#}"),
                SetError::Service { error, .. } => panic!("unexpected error: {error:#}"),
            }

            // Let any queued option/changed announcements flush.
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            while let Some(rec) = ev_cursor.try_recv() {
                if let mare_kernel::HeadlessRecord::Event(ev) = rec.record {
                    panic!("invalid batch must not emit option/changed: {:?}", ev.payload);
                }
            }

            // Provenance (`mare.config_sources`), `runtime_base`, `mare.o`, and `kernel.config()` must be intact.
            assert_eq!(lua.load("return mare.o.border").eval::<String>().unwrap(), "rounded");
            assert_eq!(lua.load("return mare.config_sources().border.layer").eval::<String>().unwrap(), "user");
            assert_eq!(lua.load("return mare.o.plugins.timeout").eval::<i64>().unwrap(), 120);
            assert_eq!(
                lua.load("return mare.config_sources()['plugins.timeout'].layer").eval::<String>().unwrap(),
                "user"
            );
            assert_eq!(lua.load("return mare.o.policy_timeout_ms").eval::<i64>().unwrap(), 30000);
            assert!(
                lua.load("return mare.config_sources().policy_timeout_ms == nil").eval::<bool>().unwrap(),
                "invalid batch must not leave runtime source on policy_timeout_ms: {:?}",
                lua.load("return mare.config_sources().policy_timeout_ms").eval::<mlua::Value>().unwrap()
            );
            assert_eq!(
                host.kernel.config().get("policy_timeout_ms").cloned(),
                prior_kernel_timeout,
                "invalid batch must not leave null or stale policy_timeout_ms in kernel.config()"
            );
            let state_tbl = mare_shared::lua::core::config::state(lua).unwrap();
            let runtime_base: mlua::Value = state_tbl.raw_get("runtime_base").unwrap();
            if let mlua::Value::Table(rb) = runtime_base {
                for k in ["border", "policy_timeout_ms", "plugins"] {
                    let v: mlua::Value = rb.raw_get(k).unwrap();
                    assert!(v.is_nil(), "invalid batch must not leave stale runtime_base[{k}] = {v:?}");
                }
            }

            // Positive control: valid batch updates provenance/runtime_base and emits option/changed after commit.
            let ok_values: Map<String, J> = serde_json::from_value(json!({
                "border": "thick",
                "policy_timeout_ms": 1234,
                "plugins.timeout": 60,
            }))
            .unwrap();
            assert!(
                set_with_service_caller(
                    &host.kernel,
                    &ok_values,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
                .is_ok()
            );
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            let mut changed_names = Vec::new();
            while let Some(rec) = ev_cursor.try_recv() {
                if let mare_kernel::HeadlessRecord::Event(ev) = rec.record
                    && let Some(name) = ev.payload.get("name").and_then(J::as_str)
                {
                    changed_names.push(name.to_owned());
                }
            }
            assert!(changed_names.contains(&"border".to_owned()), "{changed_names:?}");
            assert!(changed_names.contains(&"policy_timeout_ms".to_owned()), "{changed_names:?}");
            assert!(changed_names.contains(&"plugins".to_owned()), "{changed_names:?}");
            assert_eq!(lua.load("return mare.config_sources().border.layer").eval::<String>().unwrap(), "runtime");
            assert_eq!(
                lua.load("return mare.config_sources().policy_timeout_ms.layer").eval::<String>().unwrap(),
                "runtime"
            );
            assert_eq!(
                lua.load("return mare.config_sources()['plugins.timeout'].layer").eval::<String>().unwrap(),
                "runtime"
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
async fn concurrent_options_set_and_reentrant_mare_o_preserve_announcements() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-conc-test-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            let cfg_dir = dir.0.join("config");
            std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
            std::fs::write(
                cfg_dir.join("plugins/coldplug.lua"),
                r#"return {
                        name = "coldplug",
                        config_schema = {
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if ev.name == "plugins.coldplug.live_flag" and ev.value == false and not ev.restore then
                                    error("coldplug owner refused")
                                end
                            end)
                        end,
                    }"#,
            )
            .unwrap();
            std::fs::write(cfg_dir.join("init.lua"), "mare.setup { model = 'faux/echo', border = 'rounded' }\n")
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

            let (_h, mut ev_cursor) = host.kernel.open_headless_cursor(std::sync::Arc::new(|name| {
                (name == "option/changed").then_some(mare_kernel::HeadlessSelection { required: true, selected: true })
            }));

            // Batch A commits `model` + `border` + `plugins.timeout`, suspending inside `service_set`.
            let entered = std::rc::Rc::new(tokio::sync::Notify::new());
            let release = std::rc::Rc::new(tokio::sync::Notify::new());
            let entered_a = entered.clone();
            let release_a = release.clone();
            let k_a = host.kernel.clone();
            let batch_a = tokio::task::spawn_local(async move {
                let values: Map<String, J> = serde_json::from_value(json!({
                    "model": "faux/echo2",
                    "border": "thick",
                    "plugins.timeout": 60,
                }))
                .unwrap();
                set_with_service_caller(
                    &k_a,
                    &values,
                    false,
                    move |_svc, _m, _v| {
                        let entered = entered_a.clone();
                        let release = release_a.clone();
                        async move {
                            entered.notify_one();
                            release.notified().await;
                            Ok::<(), anyhow::Error>(())
                        }
                    },
                    |e| e.to_string(),
                )
                .await
            });

            entered.notified().await;

            // While Batch A is awaiting `service_set`:
            // 1) Re-entrant `mare.o` write must emit `option/changed` immediately (never stolen by Batch A).
            host.lua().load("mare.o.stall_ms = 5000").exec().unwrap();
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            let mut reentrant_names = Vec::new();
            while let Some(rec) = ev_cursor.try_recv() {
                if let mare_kernel::HeadlessRecord::Event(ev) = rec.record
                    && let Some(name) = ev.payload.get("name").and_then(J::as_str)
                {
                    reentrant_names.push(name.to_owned());
                }
            }
            assert_eq!(reentrant_names, vec!["stall_ms"], "re-entrant mare.o write must not be deferred");

            // 2) Concurrent Batch B is spawned concurrently; `options_write_gate` serializes it behind Batch A
            //    until Batch A releases, after which Batch B applies `policy_timeout_ms` and refuses
            //    `plugins.coldplug.live_flag` (announcing `policy_timeout_ms`, never `plugins.coldplug.live_flag`).
            let k_b = host.kernel.clone();
            let batch_b = tokio::task::spawn_local(async move {
                let values_b: Map<String, J> = serde_json::from_value(json!({
                    "policy_timeout_ms": 2222,
                    "plugins.coldplug.live_flag": false,
                }))
                .unwrap();
                set_with_service_caller(
                    &k_b,
                    &values_b,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
            });
            tokio::task::yield_now().await;
            assert!(!batch_b.is_finished(), "Batch B must serialize behind Batch A's options_write_gate");

            release.notify_one();
            assert!(batch_a.await.unwrap().is_ok());
            assert!(batch_b.await.unwrap().is_err());

            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            let mut batch_names = Vec::new();
            while let Some(rec) = ev_cursor.try_recv() {
                if let mare_kernel::HeadlessRecord::Event(ev) = rec.record
                    && let Some(name) = ev.payload.get("name").and_then(J::as_str)
                {
                    batch_names.push(name.to_owned());
                }
            }
            assert!(batch_names.contains(&"border".to_owned()), "{batch_names:?}");
            assert!(batch_names.contains(&"plugins".to_owned()), "{batch_names:?}");
            assert!(batch_names.contains(&"policy_timeout_ms".to_owned()), "{batch_names:?}");
            assert!(
                !batch_names.contains(&"plugins.coldplug.live_flag".to_owned()),
                "refused option must not emit: {batch_names:?}"
            );

            // 3) Same-task re-entrant `options.set` inside `service_set` must fail instead of deadlocking.
            let k_re = host.kernel.clone();
            let reentrant_vals: Map<String, J> = serde_json::from_value(json!({ "model": "faux/echo" })).unwrap();
            let nested_err = set_with_service_caller(
                &host.kernel,
                &reentrant_vals,
                false,
                move |_svc, _m, _v| {
                    let k_inner = k_re.clone();
                    async move {
                        let inner: Map<String, J> = serde_json::from_value(json!({ "border": "rounded" })).unwrap();
                        match set_with_service_caller(
                            &k_inner,
                            &inner,
                            false,
                            |_s, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                            |e| e.to_string(),
                        )
                        .await
                        {
                            Err(SetError::InvalidArguments { message: msg, .. }) => Err(anyhow::anyhow!(msg)),
                            _ => Ok(()),
                        }
                    }
                },
                |e| e.to_string(),
            )
            .await
            .err()
            .expect("same-task re-entrant options.set must refuse");
            match nested_err {
                SetError::InvalidArguments { message: msg, .. } => {
                    assert!(msg.contains("nested options.set is not permitted"), "{msg}");
                }
                SetError::Service { error: e, .. } => {
                    let msg = e.to_string();
                    assert!(msg.contains("nested options.set is not permitted"), "{msg}");
                }
                SetError::ReloadFailed { message, .. } => panic!("unexpected ReloadFailed: {message}"),
                SetError::Internal(e) => panic!("unexpected error: {e:#}"),
            }

            host.shutdown().await;
            match prev_home {
                Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                None => unsafe { std::env::remove_var("MARE_HOME") },
            }
        })
        .await;
}

#[tokio::test]
async fn mixed_manager_and_plugin_success_emits_fresh_top_level_plugins_payload() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-mixed-ok-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            let cfg_dir = dir.0.join("config");
            std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
            std::fs::write(
                cfg_dir.join("plugins/coldplug.lua"),
                r#"return {
                        name = "coldplug",
                        config_schema = {
                            live_str = { type = "string", default = "init", apply = "live", desc = "live str" },
                        },
                        apply = function() end,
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

            let (_h, mut ev_cursor) = host.kernel.open_headless_cursor(std::sync::Arc::new(|name| {
                (name == "option/changed").then_some(mare_kernel::HeadlessSelection { required: true, selected: true })
            }));

            let values: Map<String, J> = serde_json::from_value(json!({
                "plugins.timeout": 42,
                "plugins.coldplug.live_str": "fresh-plugin",
            }))
            .unwrap();
            assert!(
                set_with_service_caller(
                    &host.kernel,
                    &values,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
                .is_ok()
            );
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            let mut leaf_val = None;
            let mut plugins_payload = None;
            while let Some(rec) = ev_cursor.try_recv() {
                if let mare_kernel::HeadlessRecord::Event(ev) = rec.record {
                    match ev.payload.get("name").and_then(J::as_str) {
                        Some("plugins.coldplug.live_str") => leaf_val = ev.payload.get("value").cloned(),
                        Some("plugins") => plugins_payload = ev.payload.get("value").cloned(),
                        _ => {}
                    }
                }
            }
            assert_eq!(leaf_val, Some(json!("fresh-plugin")));
            let plugins_obj = plugins_payload.expect("expected top-level plugins option/changed");
            assert_eq!(plugins_obj["timeout"], json!(42));
            assert_eq!(
                plugins_obj["coldplug"]["live_str"],
                json!("fresh-plugin"),
                "top-level plugins announcement must reflect post-plugin_writes C.plugins: {plugins_obj}"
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
async fn pre_init_invocation_only_numeric_options_enforce_integer_domain() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            struct EnvGuard(&'static str, Option<std::ffi::OsString>);
            impl Drop for EnvGuard {
                fn drop(&mut self) {
                    match self.1.take() {
                        Some(v) => unsafe { std::env::set_var(self.0, v) },
                        None => unsafe { std::env::remove_var(self.0) },
                    }
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-preinit-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            std::fs::create_dir_all(dir.0.join("config")).unwrap();
            let _g_home = EnvGuard("MARE_HOME", std::env::var_os("MARE_HOME"));
            let _g_wd = EnvGuard("MARE_WATCHDOG_MS", std::env::var_os("MARE_WATCHDOG_MS"));
            let _g_mem = EnvGuard("MARE_LUA_MEMORY_MB", std::env::var_os("MARE_LUA_MEMORY_MB"));
            unsafe { std::env::set_var("MARE_HOME", &dir.0) };

            // 1. Valid CLI/HostOptions.config `0` applied before init.lua.
            unsafe {
                std::env::remove_var("MARE_WATCHDOG_MS");
                std::env::remove_var("MARE_LUA_MEMORY_MB");
            }
            let host_ok = Host::new(HostOptions {
                cwd: dir.0.clone(),
                mode: mare_plugin::Mode::Print,
                config: json!({ "model": "faux/echo", "watchdog_ms": 0, "lua_memory_mb": 0 }),
                load_init: false,
                project_trusted: false,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            })
            .await
            .unwrap();
            assert_eq!(host_ok.kernel.config()["watchdog_ms"], json!(0));
            assert_eq!(host_ok.kernel.config()["lua_memory_mb"], json!(0));
            let w_ok: Vec<String> = host_ok.lua().load("return mare.config_warnings()").eval().unwrap();
            assert!(w_ok.is_empty(), "{w_ok:?}");
            host_ok.shutdown().await;

            // 2. Invalid non-integer / negative / > i64::MAX values via HostOptions.config and env vars
            //    must fall back cleanly pre-init and emit config warnings.
            unsafe {
                std::env::set_var("MARE_WATCHDOG_MS", "18446744073709551615");
                std::env::set_var("MARE_LUA_MEMORY_MB", "-5");
            }
            let host_bad = Host::new(HostOptions {
                cwd: dir.0.clone(),
                mode: mare_plugin::Mode::Print,
                config: json!({ "model": "faux/echo", "watchdog_ms": 1000.0, "lua_memory_mb": 1e20 }),
                load_init: false,
                project_trusted: false,
                args: json!({ "no_session": true }),
                no_user_plugins: false,
            })
            .await
            .unwrap();
            let w_bad: Vec<String> = host_bad.lua().load("return mare.config_warnings()").eval().unwrap();
            assert!(w_bad.iter().any(|w| w.contains("watchdog_ms")), "expected watchdog_ms warning: {w_bad:?}");
            assert!(w_bad.iter().any(|w| w.contains("lua_memory_mb")), "expected lua_memory_mb warning: {w_bad:?}");
            host_bad.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn nested_options_set_via_spawn_inside_mixed_batch_refuses_and_post_batch_spawn_succeeds() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-spawn-nested-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            let cfg_dir = dir.0.join("config");
            std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
            std::fs::write(
                cfg_dir.join("plugins/coldplug.lua"),
                r#"return {
                        name = "coldplug",
                        inject = { "options" },
                        config_schema = {
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if ev.name == "plugins.coldplug.live_flag" and ev.value == false and not ev.restore then
                                    local ok1, err1 = pcall(function()
                                        return ctx.options:set({ border = "double" })
                                    end)
                                    local h_in = mare.task.spawn(function()
                                        return pcall(function()
                                            return ctx.options:set({ border = "thick" })
                                        end)
                                    end)
                                    local ok2, err2 = h_in:wait()
                                    mare._nested_results = { ok1 = ok1, err1 = tostring(err1), ok2 = ok2, err2 = tostring(err2) }
                                    mare._after_handle = mare.task.spawn(function()
                                        while not mare._release_after do
                                            mare.task.sleep(5)
                                        end
                                        return pcall(function()
                                            return ctx.options:set({ border = "hidden" })
                                        end)
                                    end)
                                end
                            end)
                        end,
                    }"#,
            )
            .unwrap();
            std::fs::write(
                cfg_dir.join("init.lua"),
                "mare.setup { model = 'faux/echo', border = 'rounded' }\n",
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

            let values: Map<String, J> = serde_json::from_value(json!({
                "border": "single",
                "plugins.coldplug.live_flag": false,
            }))
            .unwrap();
            match set_with_service_caller(
                &host.kernel,
                &values,
                false,
                |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                |e| e.to_string(),
            )
            .await
            {
                Ok(_) => {}
                Err(SetError::InvalidArguments { message: msg, .. }) => panic!("outer mixed batch failed: {msg}"),
                Err(SetError::ReloadFailed { message, .. }) => panic!("unexpected ReloadFailed: {message}"),
                Err(SetError::Internal(e)) => panic!("unexpected error: {e:#}"),
                Err(SetError::Service { error, .. }) => panic!("unexpected error: {error:#}"),
            }

            let (ok1, err1, ok2, err2): (bool, String, bool, String) = host
                .lua()
                .load("return mare._nested_results.ok1, mare._nested_results.err1, mare._nested_results.ok2, mare._nested_results.err2")
                .eval()
                .unwrap();
            assert!(!ok1, "direct nested ctx.options:set must fail");
            assert!(err1.contains("nested options.set is not permitted"), "{err1}");
            assert!(!ok2, "spawned nested ctx.options:set during batch must fail");
            assert!(err2.contains("nested options.set is not permitted"), "{err2}");

            let (after_ok, after_err): (bool, Value) = host
                .lua()
                .load("mare._release_after = true; local ok, err = mare._after_handle:wait(); return ok, err")
                .eval_async()
                .await
                .unwrap();
            assert!(after_ok, "post-batch spawned ctx.options:set must succeed: {after_err:?}");
            assert_eq!(host.kernel.config()["border"], json!("hidden"));

            host.shutdown().await;
            match prev_home {
                Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                None => unsafe { std::env::remove_var("MARE_HOME") },
            }
        })
        .await;
}

#[tokio::test]
async fn succeeding_mixed_batch_skips_stale_announcement_for_superseded_core_option() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-superseded-ok-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            let cfg_dir = dir.0.join("config");
            std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
            std::fs::write(
                cfg_dir.join("plugins/coldplug.lua"),
                r#"return {
                        name = "coldplug",
                        config_schema = {
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if ev.name == "plugins.coldplug.live_flag" and ev.value == false and not ev.restore then
                                    mare.o.border = "double"
                                end
                            end)
                        end,
                    }"#,
            )
            .unwrap();
            std::fs::write(cfg_dir.join("init.lua"), "mare.setup { model = 'faux/echo', border = 'rounded' }\n")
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

            let (_h, mut ev_cursor) = host.kernel.open_headless_cursor(std::sync::Arc::new(|name| {
                (name == "option/changed").then_some(mare_kernel::HeadlessSelection { required: true, selected: true })
            }));

            let values: Map<String, J> = serde_json::from_value(json!({
                "border": "single",
                "plugins.coldplug.live_flag": false,
            }))
            .unwrap();
            assert!(
                set_with_service_caller(
                    &host.kernel,
                    &values,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
                .is_ok(),
                "mixed batch must succeed"
            );

            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            let mut border_vals = Vec::new();
            while let Some(rec) = ev_cursor.try_recv() {
                if let mare_kernel::HeadlessRecord::Event(ev) = rec.record
                    && ev.payload.get("name").and_then(J::as_str) == Some("border")
                {
                    border_vals.push(ev.payload["value"].as_str().unwrap_or_default().to_owned());
                }
            }
            assert_eq!(border_vals, vec!["double"]);
            assert_eq!(host.kernel.config()["border"], json!("double"));

            host.shutdown().await;
            match prev_home {
                Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                None => unsafe { std::env::remove_var("MARE_HOME") },
            }
        })
        .await;
}

#[tokio::test]
async fn pure_plugin_config_run_inside_worker_refuses_core_options_set_and_avoids_gate_deadlock() {
    tokio::task::LocalSet::new()
        .run_until(async {
            struct TempDir(std::path::PathBuf);
            impl Drop for TempDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-cfgtxn-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            let cfg_dir = dir.0.join("config");
            std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
            std::fs::write(
                cfg_dir.join("plugins/coldplug.lua"),
                r#"return {
                        name = "coldplug",
                        inject = { "options" },
                        config_schema = {
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if mare._probe_apply and ev.name == "plugins.coldplug.live_flag" and ev.value == false and not ev.restore then
                                    mare._probe_apply = false
                                    mare._entered = true
                                    while not mare._release do
                                        mare.task.sleep(5)
                                    end
                                    local ok1, err1 = pcall(function()
                                        return ctx.options:set({ border = "single" })
                                    end)
                                    local h_in = mare.task.spawn(function()
                                        return pcall(function()
                                            return ctx.options:set({ border = "double" })
                                        end)
                                    end)
                                    local ok2, err2 = h_in:wait()
                                    mare._pure_apply_results = {
                                        ok1 = ok1,
                                        err1 = tostring(err1),
                                        ok2 = ok2,
                                        err2 = tostring(err2),
                                    }
                                    mare._after_handle = mare.task.spawn(function()
                                        while not mare._release_after do
                                            mare.task.sleep(5)
                                        end
                                        return pcall(function()
                                            return ctx.options:set({ border = "thick" })
                                        end)
                                    end)
                                end
                            end)
                            ctx:on("option/changed", function(ev)
                                if mare._test_changed_set and ev.name == "plugins.coldplug.live_flag" then
                                    mare._test_changed_set = false
                                    local ok3, err3 = pcall(function()
                                        return ctx.options:set({ border = "hidden" })
                                    end)
                                    mare._changed_result = { ok = ok3, err = tostring(err3) }
                                end
                            end)
                        end,
                    }"#,
            )
            .unwrap();
            std::fs::write(
                cfg_dir.join("init.lua"),
                "mare.setup { model = 'faux/echo', border = 'rounded' }\n",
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

            host.lua().load("mare._probe_apply = true; mare._test_changed_set = true").exec().unwrap();

            // Batch B: pure `plugin_writes` inside `start_worker` (`touches_core_or_llm == false`).
            let k_b = host.kernel.clone();
            let batch_b = tokio::task::spawn_local(async move {
                let values_b: Map<String, J> =
                    serde_json::from_value(json!({ "plugins.coldplug.live_flag": false })).unwrap();
                set_with_service_caller(
                    &k_b,
                    &values_b,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
            });

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
            loop {
                if host.lua().load("return mare._entered == true").eval::<bool>().unwrap() {
                    break;
                }
                assert!(tokio::time::Instant::now() < deadline, "Batch B must enter option/apply");
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }

            // Batch A: mixed batch acquiring `options_write_gate` and queuing behind Batch B in `config_submit`.
            let k_a = host.kernel.clone();
            let batch_a = tokio::task::spawn_local(async move {
                let values_a: Map<String, J> = serde_json::from_value(json!({
                    "border": "single",
                    "plugins.coldplug.live_flag": true,
                }))
                .unwrap();
                set_with_service_caller(
                    &k_a,
                    &values_a,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
            });
            tokio::task::yield_now().await;
            assert!(!batch_a.is_finished(), "Batch A must be queued behind Batch B in config_submit");

            // Release Batch B: its re-entrant core `options.set` calls must refuse immediately without
            // deadlocking against Batch A's `options_write_gate`.
            host.lua().load("mare._release = true").exec().unwrap();

            let res_b = tokio::time::timeout(std::time::Duration::from_secs(5), batch_b)
                .await
                .expect("Batch B must finish without gate deadlock")
                .unwrap();
            assert!(res_b.is_ok(), "Batch B must finish cleanly");
            let res_a = tokio::time::timeout(std::time::Duration::from_secs(5), batch_a)
                .await
                .expect("Batch A must finish without gate deadlock")
                .unwrap();
            assert!(res_a.is_ok(), "Batch A must commit cleanly");

            let (ok1, err1, ok2, err2): (bool, String, bool, String) = host
                .lua()
                .load("return mare._pure_apply_results.ok1, mare._pure_apply_results.err1, mare._pure_apply_results.ok2, mare._pure_apply_results.err2")
                .eval()
                .unwrap();
            assert!(!ok1, "direct core options.set inside pure-plugin option/apply must fail");
            assert!(
                err1.contains("options.set inside option/apply of an active config write is not permitted"),
                "{err1}"
            );
            assert!(!ok2, "spawned core options.set inside pure-plugin option/apply must fail");
            assert!(
                err2.contains("options.set inside option/apply of an active config write is not permitted"),
                "{err2}"
            );

            // `option/changed` callback (`announce`) is NOT inside `config_run`, so `options.set` succeeds.
            let changed_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
            loop {
                if host.lua().load("return mare._changed_result ~= nil").eval::<bool>().unwrap() {
                    break;
                }
                assert!(tokio::time::Instant::now() < changed_deadline, "option/changed callback must run");
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let (changed_ok, changed_err): (bool, String) =
                host.lua().load("return mare._changed_result.ok, mare._changed_result.err").eval().unwrap();
            assert!(changed_ok, "option/changed options.set must succeed: {changed_err}");

            // Detached task spawned during `option/apply` runs cleanly after `config_run` exits.
            let (after_ok, after_err): (bool, Value) = host
                .lua()
                .load("mare._release_after = true; return mare._after_handle:wait()")
                .eval_async()
                .await
                .unwrap();
            assert!(after_ok, "post-write spawned options.set must succeed: {after_err:?}");
            assert_eq!(host.kernel.config()["border"], json!("thick"));

            host.shutdown().await;
            match prev_home {
                Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                None => unsafe { std::env::remove_var("MARE_HOME") },
            }
        })
        .await;
}
