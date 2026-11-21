//! Versioned state and credential artifact regressions.

use super::*;

/// dsh `packages/schedule/schedule/tests/storage-evolution.spec.ts:165`: unsupported versions
/// must reject both reads and writes and leave the original bytes untouched.
#[tokio::test]
async fn artifact_state_versions_fail_closed() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let path = env.home.path().join("state/state.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let cases = [
            "",
            " ",
            r#"{}"#,
            r#"{"version":null}"#,
            r#"{"version":true}"#,
            r#"{"version":"1"}"#,
            r#"{"version":1.0}"#,
            r#"{"version":-1}"#,
            r#"{"version":0}"#,
            r#"{"version":2}"#,
        ];
        let mut violations = Vec::new();
        for raw in cases {
            std::fs::write(&path, raw).unwrap();
            let (read_rejected, err): (bool, String) =
                eval(&h, "local v, e = mare.state.read(); return v == nil, tostring(e)").await;
            let write_rejected: bool = eval(&h, "return not pcall(mare.state.set, 'k', 'v')").await;
            let intact = std::fs::read_to_string(&path).unwrap() == raw;
            if !read_rejected || !err.contains("corrupt") || !write_rejected || !intact {
                violations
                    .push(format!("{raw:?}: read={read_rejected} err={err} write={write_rejected} intact={intact}"));
            }
        }
        assert!(violations.is_empty(), "{}", violations.join("\n"));
        h.shutdown().await;
    })
    .await;
}

/// Codex `codex-rs/login/src/auth/storage_tests.rs:44`: refused credential writes preserve
/// the existing bytes; Kimi Code `apps/kimi-code/test/utils/persistence.test.ts:56`: reject type errors.
#[tokio::test]
async fn artifact_auth_versions_fail_closed() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENAI_API_KEY", "env-must-not-bypass-corrupt-auth");
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "LLM", h.service_table("llm").unwrap());
        let path = env.config_dir().join("auth.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let cases = [
            "", " ", r#"{}"#, r#"{"version":null}"#, r#"{"version":true}"#,
            r#"{"version":"1"}"#, r#"{"version":1.0}"#, r#"{"version":-1}"#,
            r#"{"version":0}"#, r#"{"version":2}"#,
        ];
        let mut violations = Vec::new();
        for raw in cases {
            mare_shared::paths::write_atomic(&path, raw.as_bytes(), WriteMode::Private).unwrap();
            let (read_rejected, err): (bool, String) =
                eval(&h, "local ok, e = pcall(LLM.auth_get, LLM, 'openai'); return not ok, tostring(e)").await;
            let write_rejected: bool =
                eval(&h, "return not pcall(LLM.auth_set, LLM, 'openai', {key='new'})").await;
            let fallback_rejected: bool =
                eval(&h, "return not pcall(LLM.api_key, LLM, 'openai', {'OPENAI_API_KEY'})").await;
            let intact = std::fs::read_to_string(&path).unwrap() == raw;
            if !read_rejected || !err.contains("corrupt") || !write_rejected || !fallback_rejected || !intact {
                violations.push(format!("{raw:?}: read={read_rejected} err={err} write={write_rejected} fallback={fallback_rejected} intact={intact}"));
            }
        }
        assert!(violations.is_empty(), "{}", violations.join("\n"));
        h.shutdown().await;
    })
    .await;
}

/// Codex `codex-rs/login/src/auth/storage_tests.rs:44`: a read failure must not replace credentials.
#[tokio::test]
async fn artifact_auth_read_error_never_overwrites() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "LLM", h.service_table("llm").unwrap());
        exec(&h, r#"LLM:auth_set("openai", { key = "existing" })"#).await;
        let path = env.config_dir().join("auth.json");
        let before = std::fs::read(&path).unwrap();
        let (ok, err): (bool, String) = eval(
            &h,
            r#"local read = mare.fs.read
               mare.fs.read = function(path, ...)
                 if path == mare.paths.auth then return nil, "simulated I/O failure" end
                 return read(path, ...)
               end
               local ok, e = pcall(LLM.auth_set, LLM, "openai", {key="replacement"})
               mare.fs.read = read
               return ok, tostring(e)"#,
        )
        .await;
        assert!(!ok && err.contains("read"), "read failure must be returned: {err}");
        assert_eq!(std::fs::read(&path).unwrap(), before, "read failure must not replace credentials");
        h.shutdown().await;
    })
    .await;
}

/// trust.rs:504-514 preserves unknown fields; Kimi persistence.test.ts:46 checks roundtrip.
#[tokio::test]
async fn artifact_versioned_files_keep_unknown_fields_on_rewrite() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "LLM", h.service_table("llm").unwrap());
        let state = env.home.path().join("state/state.json");
        let auth = env.config_dir().join("auth.json");
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
        let extra =
            serde_json::json!({"none": null, "empty": {}, "items": [null, {}, []], "integer": 9007199254740993_i64});
        let state_before = serde_json::json!({"version": 1, "extra": extra});
        let auth_before = serde_json::json!({"version": 1, "extra": extra});
        mare_shared::paths::write_atomic(&state, state_before.to_string().as_bytes(), WriteMode::Private).unwrap();
        mare_shared::paths::write_atomic(&auth, auth_before.to_string().as_bytes(), WriteMode::Private).unwrap();
        exec(&h, r#"mare.state.set("fresh", "ok"); LLM:auth_set("openai", {key="new"})"#).await;
        let state_after: serde_json::Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
        let auth_after: serde_json::Value = serde_json::from_slice(&std::fs::read(&auth).unwrap()).unwrap();
        assert_eq!(
            (state_after["extra"].clone(), auth_after["extra"].clone()),
            (state_before["extra"].clone(), auth_before["extra"].clone()),
            "versioned files must preserve unknown fields"
        );
        assert_eq!(state_after["version"], 1);
        assert_eq!(auth_after["version"], 1);
        h.shutdown().await;
    })
    .await;
}

/// Codex `codex-rs/login/src/auth/storage_tests.rs:71`: compare-and-save must accept the
/// observed credential but never overwrite a newer one.
#[tokio::test]
async fn auth_expected_record_with_null_fields_commits_once() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "LLM", h.service_table("llm").unwrap());
        let path = env.config_dir().join("auth.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let initial = serde_json::json!({"version":1,"openai":{"key":"old","extra":null},"other":{"nested":[null,{}]}});
        mare_shared::paths::write_atomic(&path, initial.to_string().as_bytes(), WriteMode::Private).unwrap();
        let (committed, stale): (bool, bool) = eval(
            &h,
            r#"local previous = LLM:auth_get("openai")
               local first = LLM:auth_set("openai", {key="new"}, {expected=previous})
               local stale = LLM:auth_set("openai", {key="stale"}, {expected=previous})
               return first, stale"#,
        )
        .await;
        assert!(committed, "the record returned by auth_get must match the stored record");
        assert!(!stale, "a stale record must not replace a newer credential");
        let after: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(after["openai"]["key"], "new");
        assert_eq!(after["other"], initial["other"]);
        h.shutdown().await;
    })
    .await;
}
