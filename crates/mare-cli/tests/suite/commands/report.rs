//! `/report`: redaction, home collapsing, no-clobber persistence, and session opt-in.

use super::*;

fn lua_long_string(s: &str) -> String {
    format!("[==[{s}]==]")
}

fn find_single_report(dir: &std::path::Path) -> std::path::PathBuf {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("md"))
        .collect();
    files.sort();
    assert_eq!(files.len(), 1, "expected exactly one report in {dir:?}, got {files:?}");
    files.pop().unwrap()
}

/// Seeded credentials and the synthetic non-ASCII home (in all three spellings) never reach
/// `/report`, prefix siblings stay intact, and non-secret markers from every source are present.
#[tokio::test]
async fn report_redacts_secrets_and_collapses_non_ascii_home() {
    local(async {
        let env = TestEnv::new().await;
        let state = env.home.path().join("state");
        let log_dir = state.join("log");
        let crashes = state.join("crashes").join("1800000000000");
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::create_dir_all(&crashes).unwrap();

        let key_secret = "sk-ant-api03-abcdefghijklmnopqrstuv";
        let bearer_secret = "report-secret-bearer-token-123456";
        let home_unix = "/Users/İsmail";
        let home_win = r"C:\Users\İsmail";
        let home_win_slash = "C:/Users/İsmail";
        let home_win_json = r"C:\\Users\\İsmail";
        let sibling_unix = "/Users/İsmailx/notes";
        let sibling_win = r"C:\Users\İsmailx\notes";

        let log_marker = "report-log-visible-marker";
        let crash_marker = "report-crash-visible-marker";
        let table_marker = "table-path-tail";

        std::fs::write(
            log_dir.join("mare.log"),
            format!(
                "INFO {log_marker} api_key={key_secret} Authorization: Bearer {bearer_secret}\n\
                 INFO home_unix={home_unix}/proj sibling={sibling_unix}\n\
                 INFO cannot write {home_unix}. sibling_dot={home_unix}.bak/notes\n\
                 INFO home_win={home_win}\\proj home_win_slash={home_win_slash}/proj sibling_win={sibling_win}\n\
                 INFO cannot write {home_win}. sibling_win_dot={home_win}.bak\\notes\n"
            ),
        )
        .unwrap();
        std::fs::write(
            crashes.join("report.txt"),
            format!(
                "panic {crash_marker} token={key_secret} Bearer {bearer_secret}\n\
                 path={home_unix}/crash\n\
                 win_path={home_win}\\crash\n"
            ),
        )
        .unwrap();

        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(plugins_dir.join("report-fixture")).unwrap();
        std::fs::write(
            plugins_dir.join("report-fixture/init.lua"),
            r#"return {
                name = "report-fixture",
                config_schema = {
                    endpoint = { type = "string", desc = "fixture endpoint" },
                    paths = { type = "table", desc = "fixture paths" },
                },
                apply = function() end,
            }"#,
        )
        .unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                r#"mare.o.plugins["report-fixture"] = {{}}
                mare.o.plugins["report-fixture"].endpoint = "https://h.invalid/v1?api_key={key_secret}"
                mare.o.plugins["report-fixture"].paths = {{
                    unix = "{home_unix}/{table_marker}",
                    win = [==[{home_win}\{table_marker}]==],
                    win_slash = "{home_win_slash}/{table_marker}",
                    sibling = "{sibling_unix}",
                }}"#
            ),
        )
        .unwrap();

        let h = env.host().user_config(false).faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());

        let reports_dir = state.join("reports");
        // Pass 1: Unix non-ASCII home with prefix sibling.
        exec(&h, &format!("mare.env.home = {}", lua_long_string(home_unix))).await;
        let receipt_unix: String = eval(&h, r#"return CM:run("/report").result or """#).await;
        let toast_unix = notices(&h).await;
        let form_url = "https://github.com/signalridge/mare/issues/new?template=bug-report.yml";
        assert!(receipt_unix.contains("Report saved to"), "expected receipt: {receipt_unix}");
        assert!(receipt_unix.contains(form_url), "returned receipt must keep URL: {receipt_unix}");
        assert!(!receipt_unix.contains(home_unix), "receipt leaked home: {receipt_unix}");
        assert!(toast_unix.contains("Report saved to"), "expected toast: {toast_unix}");
        assert!(toast_unix.contains("top of the file"), "toast must point to top of file: {toast_unix}");
        assert!(!toast_unix.contains(form_url), "toast must not embed long URL: {toast_unix}");
        let path_unix = find_single_report(&reports_dir);
        let body_unix = std::fs::read_to_string(&path_unix).unwrap();
        assert!(
            body_unix.starts_with(&format!("# mare report\nBug report form: {form_url}\n")),
            "bug report form URL must sit right under title:\n{body_unix}"
        );

        for secret in [key_secret, bearer_secret] {
            assert!(!body_unix.contains(secret), "secret leaked into report:\n{body_unix}");
        }
        assert!(!body_unix.contains(&format!("{home_unix}/")), "unix home leaked:\n{body_unix}");
        assert!(!body_unix.contains(r"\Users\İsmail\"), "backslash form of unix home leaked:\n{body_unix}");
        assert!(!body_unix.contains(r"\\Users\\İsmail\\"), "json-escaped form of unix home leaked:\n{body_unix}");
        assert!(body_unix.contains("cannot write ~."), "home before period must collapse:\n{body_unix}");
        assert!(body_unix.contains(&format!("{home_unix}.bak/notes")), "dot sibling must stay intact:\n{body_unix}");
        assert!(body_unix.contains(sibling_unix), "prefix sibling was damaged:\n{body_unix}");
        assert!(body_unix.contains(&format!("~/{table_marker}")), "home in table option not collapsed:\n{body_unix}");
        assert!(body_unix.contains(log_marker), "missing log marker:\n{body_unix}");
        assert!(body_unix.contains(crash_marker), "missing crash marker:\n{body_unix}");
        assert!(body_unix.contains("plugins.report-fixture.endpoint"), "missing fixture option name:\n{body_unix}");
        assert!(body_unix.contains("Shared log"), "log section must be labelled shared:\n{body_unix}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path_unix).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "report file must be mode 0600, got {mode:o}");
        }

        // Pass 2: Windows non-ASCII home (tests raw, slash-flipped, and JSON-escaped forms on all OSes).
        std::fs::remove_file(&path_unix).unwrap();
        exec(&h, &format!("mare.env.home = {}", lua_long_string(home_win))).await;
        exec(&h, r#"CM:run("/report")"#).await;
        let path_win = find_single_report(&reports_dir);
        let body_win = std::fs::read_to_string(&path_win).unwrap();

        assert!(!body_win.contains(&format!(r"{home_win}\")), "raw windows home leaked:\n{body_win}");
        assert!(!body_win.contains(&format!("{home_win_slash}/")), "slash-flipped windows home leaked:\n{body_win}");
        assert!(!body_win.contains(&format!(r"{home_win_json}\\")), "json-escaped windows home leaked:\n{body_win}");
        assert!(body_win.contains("cannot write ~."), "windows home before period must collapse:\n{body_win}");
        assert!(
            body_win.contains(&format!(r"{home_win}.bak\notes")),
            "windows dot sibling must stay intact:\n{body_win}"
        );
        assert!(body_win.contains(sibling_win), "windows prefix sibling was damaged:\n{body_win}");
        assert!(
            body_win.contains(&format!(r"~\\{table_marker}")),
            "json-escaped home in table option not collapsed:\n{body_win}"
        );
        h.shutdown().await;
    })
    .await
}

/// Same-second `/report` calls never clobber: the second writes `<ts>-2.md` with fresh content.
#[tokio::test]
async fn report_never_clobbers_existing_files() {
    local(async {
        let env = TestEnv::new().await;
        let log_dir = env.home.path().join("state").join("log");
        let reports_dir = env.home.path().join("state").join("reports");
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::write(log_dir.join("mare.log"), "INFO first-run-marker\n").unwrap();

        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"mare.date = function() return "20261228-104107" end"#).await;

        exec(&h, r#"CM:run("/report")"#).await;
        let first = reports_dir.join("20261228-104107.md");
        assert!(first.exists(), "expected first report at {first:?}");

        std::fs::write(log_dir.join("mare.log"), "INFO first-run-marker\nINFO second-run-marker\n").unwrap();
        exec(&h, r#"CM:run("/report")"#).await;
        let second = reports_dir.join("20261228-104107-2.md");
        assert!(second.exists(), "expected second report at {second:?}");

        let body1 = std::fs::read_to_string(&first).unwrap();
        let body2 = std::fs::read_to_string(&second).unwrap();
        assert!(body1.contains("first-run-marker") && !body1.contains("second-run-marker"), "{body1}");
        assert!(body2.contains("second-run-marker"), "{body2}");

        let bad: String = eval(
            &h,
            r#"
            local ok, err = pcall(function() return CM:run("/report bogus") end)
            assert(not ok, "bad argument must fail")
            return type(err) == "table" and tostring(err.message or err.code) or tostring(err)
            "#,
        )
        .await;
        assert!(bad.contains("Usage: /report [session]"), "unexpected usage error: {bad}");
        assert!(!reports_dir.join("20261228-104107-3.md").exists(), "bad argument must not write a report");
        h.shutdown().await;
    })
    .await
}

/// Conversation messages appear only with `/report session`, and oversized tool-call arguments
/// are cut to about 2 KB with the cut marker.
#[tokio::test]
async fn report_includes_conversation_only_on_opt_in_and_caps_blocks() {
    local(async {
        let env = TestEnv::new().await;
        let user_marker = "report-session-opt-in-marker";
        let big_arg = "x".repeat(10 * 1024);
        let h = env
            .host()
            .faux(json!([
                { "tool_calls": [{ "id": "c1", "name": "write", "arguments": { "path": "a.txt", "content": big_arg } }] },
                { "text": "done" }
            ]))
            .build()
            .await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        h.prompt(user_marker, json!({})).await.unwrap();

        let reports_dir = env.home.path().join("state").join("reports");
        // Diagnostics-only `/report` must omit the conversation.
        exec(&h, r#"CM:run("/report")"#).await;
        let diag_path = find_single_report(&reports_dir);
        let diag_body = std::fs::read_to_string(&diag_path).unwrap();
        assert!(!diag_body.contains(user_marker), "diagnostics-only report leaked user text:\n{diag_body}");
        assert!(!diag_body.contains("## Recent messages"), "unexpected messages section:\n{diag_body}");

        // `/report session` includes the conversation, cuts the 10 KB tool argument, and redacts
        // a >2 KB PEM key block and a token crossing the 2 KB boundary BEFORE cutting.
        let key_lines: String =
            (1..=60).map(|i| format!("KEYBODYLINE{i:02}{}\n", "K".repeat(52))).collect();
        let pem_block = format!(
            "-----BEGIN RSA PRIVATE KEY-----\n{key_lines}-----END RSA PRIVATE KEY-----\n"
        );
        let crossing_prefix = "sk-ant-api03-cross";
        let crossing_token = format!("{crossing_prefix}boundarysecret1234567890");
        let crossing_text = format!("{} {crossing_token} tail", "p".repeat(2040));
        global(&h, "PEM_RESULT", pem_block);
        global(&h, "CROSS_RESULT", crossing_text);
        exec(
            &h,
            r#"
            local base = A:list_messages().data
            local with_secrets = {}
            for _, m in ipairs(base) do
                with_secrets[#with_secrets + 1] = m
            end
            with_secrets[#with_secrets + 1] = {
                role = "tool_result",
                tool_name = "read",
                content = { { type = "text", text = PEM_RESULT } },
            }
            with_secrets[#with_secrets + 1] = {
                role = "tool_result",
                tool_name = "read",
                content = { { type = "text", text = CROSS_RESULT } },
            }
            A.list_messages = function() return { data = with_secrets } end
            "#,
        )
        .await;

        std::fs::remove_file(&diag_path).unwrap();
        let receipt: String = eval(&h, r#"return CM:run("/report session").result or """#).await;
        assert!(receipt.contains("includes the last 10 messages"), "expected session note in receipt: {receipt}");
        let session_path = find_single_report(&reports_dir);
        let session_body = std::fs::read_to_string(&session_path).unwrap();
        let messages_part = session_body
            .split("## Recent messages")
            .nth(1)
            .unwrap_or_else(|| panic!("missing messages section:\n{session_body}"));
        assert!(messages_part.contains(user_marker), "missing user marker:\n{messages_part}");
        assert!(
            messages_part.contains("bytes cut)"),
            "10 KB tool argument should be cut with marker:\n{messages_part}"
        );
        assert!(
            !messages_part.contains(&"x".repeat(3000)),
            "10 KB tool argument was not capped at 2 KB:\n{messages_part}"
        );
        assert!(
            !messages_part.contains("KEYBODYLINE"),
            "PEM private key body leaked after cut:\n{messages_part}"
        );
        assert!(
            !messages_part.contains("BEGIN RSA PRIVATE KEY"),
            "PEM private key header leaked after cut:\n{messages_part}"
        );
        assert!(
            !messages_part.contains(crossing_prefix),
            "token crossing 2 KB boundary leaked after cut:\n{messages_part}"
        );
        assert!(
            messages_part.contains("[REDACTED]"),
            "redaction marker missing for redacted tool results:\n{messages_part}"
        );
        h.shutdown().await;
    })
    .await
}
