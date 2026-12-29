//! Built-in `read`, `write`, and `ls` tool tests.

use super::{call, host, text};
use crate::common::*;
use serde_json::json;

#[tokio::test]
async fn read_returns_numbered_lines_with_offset_and_limit() {
    local(async {
        let env = TestEnv::new().await;
        let body: String = (1..=50).map(|i| format!("line {i}\n")).collect();
        std::fs::write(env.cwd.join("f.txt"), body).unwrap();
        let h = host(&env).await;
        let r = call(&h, "read", json!({ "path": "f.txt", "offset": 10, "limit": 3 })).await;
        let t = text(&r);
        assert!(t.starts_with("10\tline 10\n11\tline 11\n12\tline 12\n"), "{t}");
        assert!(t.contains("continue with offset=13"), "{t}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn read_truncates_single_lines_over_2000_bytes_on_utf8_boundaries() {
    local(async {
        let env = TestEnv::new().await;
        let exact_2000 = "a".repeat(2000);
        let long_ascii = "b".repeat(2500);
        // 1998 ASCII bytes + 3-byte CJK char '中' (bytes 1998..2001) + trailing chars:
        // cutting at 2000 bytes must step back to 1998 without splitting '中'.
        let utf8_boundary_3 = format!("{}中trailing", "c".repeat(1998));
        // 1999 ASCII bytes + 4-byte emoji '🦀' (bytes 1999..2003) + trailing chars:
        // cutting at 2000 bytes must step back to 1999 without splitting '🦀'.
        let utf8_boundary_4 = format!("{}🦀trailing", "d".repeat(1999));
        let body = format!("{exact_2000}\n{long_ascii}\n{utf8_boundary_3}\n{utf8_boundary_4}\n");
        std::fs::write(env.cwd.join("long_lines.txt"), body).unwrap();

        let h = host(&env).await;
        let r = call(&h, "read", json!({ "path": "long_lines.txt" })).await;
        assert!(r["is_error"] != true, "{r}");
        let t = text(&r);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines.len(), 4, "{t}");
        assert_eq!(lines[0], format!("1\t{exact_2000}"), "2000-byte line must not be truncated");
        assert_eq!(lines[1], format!("2\t{} ... [line truncated at 2000 bytes]", "b".repeat(2000)));
        assert_eq!(lines[2], format!("3\t{} ... [line truncated at 2000 bytes]", "c".repeat(1998)));
        assert_eq!(lines[3], format!("4\t{} ... [line truncated at 2000 bytes]", "d".repeat(1999)));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn read_of_an_image_returns_an_image_block() {
    local(async {
        let env = TestEnv::new().await;
        // 1×1 transparent PNG
        const PNG: [u8; 67] = [
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
            0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00,
            0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d,
            0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        std::fs::write(env.cwd.join("dot.png"), PNG).unwrap();
        let h = host(&env).await;
        let r = call(&h, "read", json!({ "path": "dot.png" })).await;
        assert!(r["is_error"] != true, "{r}");
        assert!(r["content"].as_array().is_some_and(|c| c.iter().any(|b| b["type"] == "image")), "{r}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn write_creates_parent_directories() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        // a new file needs no prior read
        let r = call(&h, "write", json!({ "path": "deep/er/new.txt", "content": "hi\n" })).await;
        assert!(r["is_error"] != true, "{r}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("deep/er/new.txt")).unwrap(), "hi\n");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn ls_limit_notes_the_remaining_entries() {
    local(async {
        let env = TestEnv::new().await;
        for i in 0..12 {
            std::fs::write(env.cwd.join(format!("f{i:02}")), "").unwrap();
        }
        let h = host(&env).await;
        let t = text(&call(&h, "ls", json!({ "limit": 5 })).await);
        assert!(t.contains("[… 7 more entries]"), "{t}");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn binary_files_and_binary_output_are_refused_or_cleaned_with_a_note() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("blob.bin"), b"\x7fELF\x02\x01\x01\0\0\0junk").unwrap();
        let h = host(&env).await;
        let r = call(&h, "read", json!({ "path": "blob.bin" })).await;
        assert!(
            r["is_error"] == true
                && text(&r).contains("ELF executable")
                && text(&r).contains("14 bytes")
                && r["error_code"] == "binary_file",
            "{r}"
        );
        let r = call(&h, "bash", json!({ "command": "printf 'a\\000b\\001c\\n'" })).await;
        let t = text(&r);
        assert!(t.contains("binary data") && t.contains("abc") && !t.contains('\0'), "{t:?}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn read_rejects_non_positive_offset_and_limit() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("sample.txt"), "one\ntwo\nthree\n").unwrap();
        let h = host(&env).await;
        for args in [
            json!({ "path": "sample.txt", "offset": 0 }),
            json!({ "path": "sample.txt", "offset": -1 }),
            json!({ "path": "sample.txt", "limit": 0 }),
            json!({ "path": "sample.txt", "limit": -5 }),
        ] {
            let r = call(&h, "read", args.clone()).await;
            assert!(r["is_error"] == true, "expected error for {args}: {r}");
        }
        h.shutdown().await;
    })
    .await
}

/// `read` must reject non-positive offset/limit even on directories and images instead of
/// returning early before validation.
#[tokio::test]
async fn read_rejects_non_positive_offset_and_limit_on_dirs_and_images() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join("sub")).unwrap();
        // Minimal valid 1x1 PNG
        std::fs::write(
            env.cwd.join("dot.png"),
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde\x00\x00\x00\x0cIDATx\x9cc\xf8\xcf\xc0\x00\x00\x03\x01\x01\x00\xc9\xfe\x92\xef\x00\x00\x00\x00IEND\xaeB`\x82",
        )
        .unwrap();
        let h = host(&env).await;
        for args in [
            json!({ "path": "sub", "limit": 0 }),
            json!({ "path": "sub", "offset": 0 }),
            json!({ "path": "dot.png", "limit": 0 }),
            json!({ "path": "dot.png", "offset": -1 }),
        ] {
            let r = call(&h, "read", args.clone()).await;
            assert!(r["is_error"] == true, "expected error for {args}: {r}");
        }
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn ls_and_read_surface_unreadable_directory_errors_and_filter_denied_entries() {
    use std::os::unix::fs::PermissionsExt;
    struct RestoreMode(std::path::PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }
    local(async {
        let env = TestEnv::new().await;
        let locked = env.cwd.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("hidden.txt"), "secret\n").unwrap();

        let private = env.cwd.join("private");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(private.join("secret.txt"), "deny\n").unwrap();
        std::fs::write(env.cwd.join("visible.txt"), "ok\n").unwrap();

        let h = host(&env).await;

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let restore = RestoreMode(locked.clone());
        let ls_err = call(&h, "ls", json!({ "path": "locked" })).await;
        let read_err = call(&h, "read", json!({ "path": "locked" })).await;
        drop(restore);

        assert_eq!(ls_err["is_error"], true, "ls on unreadable dir must error, got: {ls_err}");
        assert!(
            !text(&ls_err).contains("(empty directory)"),
            "ls on unreadable dir must not report empty directory: {ls_err}"
        );
        assert_eq!(read_err["is_error"], true, "read on unreadable dir must error, got: {read_err}");
        assert!(
            !text(&read_err).is_empty(),
            "read on unreadable dir must explain the error, got: {read_err}"
        );

        // Policy-denied child entries must still be filtered without failing ls/read on the parent.
        exec(
            &h,
            r#"mare.proc.sandbox.set_current({ level = "workspace-write", deny_read = { "private" }, accept_partial = { "fs_deny_read" } })"#,
        )
        .await;
        let ls_parent = call(&h, "ls", json!({ "path": "." })).await;
        assert!(ls_parent["is_error"] != true, "ls with denied child must succeed: {ls_parent}");
        let ls_text = text(&ls_parent);
        assert!(ls_text.contains("visible.txt") && !ls_text.contains("private"), "{ls_text}");

        let read_parent = call(&h, "read", json!({ "path": "." })).await;
        assert!(read_parent["is_error"] != true, "read dir with denied child must succeed: {read_parent}");
        let read_text = text(&read_parent);
        assert!(read_text.contains("visible.txt") && !read_text.contains("private"), "{read_text}");

        h.shutdown().await;
    })
    .await
}

/// #696: Small `plugins.tools.max_bytes` / `max_lines` must keep `read` pagination advancing
/// on multi-byte lines and prevent retention errors on oversized `output_notice` suffixes.
#[tokio::test]
async fn small_budgets_keep_read_pagination_advancing_and_retention_non_failing() {
    local(async {
        let env = TestEnv::new().await;
        let line1 = "中".repeat(40); // 120 UTF-8 bytes > max_bytes=100, yet 40 chars < 50
        let line2 = format!("line2-{}", "b".repeat(55));
        let line3 = "line3-tail";
        std::fs::write(env.cwd.join("mb.txt"), format!("{line1}\n{line2}\n{line3}\n")).unwrap();
        let h = env
            .host()
            .no_session()
            .config(json!({ "plugins": { "tools": { "max_bytes": 100, "max_lines": 200 } } }))
            .build()
            .await;
        expose(&h);

        let r1 = call(&h, "read", json!({ "path": "mb.txt", "offset": 1 })).await;
        assert!(r1["is_error"] != true, "read page 1 failed: {r1}");
        let t1 = text(&r1);
        assert!(
            t1.contains('中') && !t1.contains("omitted: exceeds"),
            "page 1 must return a UTF-8 preview instead of dropping line 1: {t1}"
        );
        let next_offset: usize = t1
            .split("continue with offset=")
            .nth(1)
            .and_then(|rest| rest.trim_end_matches(']').parse().ok())
            .unwrap_or_else(|| panic!("expected pagination continuation in page 1: {t1}"));
        assert!(next_offset > 1, "read must advance past line 1 instead of stalling at offset=1: {t1}");

        let r2 = call(&h, "read", json!({ "path": "mb.txt", "offset": next_offset })).await;
        assert!(r2["is_error"] != true, "read page 2 failed: {r2}");
        assert!(text(&r2).contains("line3-tail"), "page 2 must read remaining tail: {}", text(&r2));
        h.shutdown().await;

        // Also test retention with tiny max_bytes=24, max_lines=1 and an oversized output_notice.
        let h_tiny = env
            .host()
            .no_session()
            .config(json!({ "plugins": { "tools": { "max_bytes": 24, "max_lines": 1 } } }))
            .build()
            .await;
        expose(&h_tiny);
        let (is_err, out_len, notice_prefix, empty_suffix_ok, nl_suffix_ok, tiny_byte_ok): (
            bool,
            usize,
            String,
            bool,
            bool,
            bool,
        ) = eval(
            &h_tiny,
            r#"
            local lib = require("mare_lib")
            T:register("tiny-notice", {
                description = "test",
                parameters = { type = "object", properties = {} },
                side_effect = "read",
                idempotent = true,
                execute = function()
                    return {
                        content = string.rep("body line\n", 40),
                        output_notice = "[output truncated; full output saved at /tmp/very-long-spill-recovery-path.txt]",
                    }
                end,
            })
            local r = T:execute({ id = "tiny-1", name = "tiny-notice", arguments = {} }, {})
            -- Verify fallback path when notice strips down to empty string (P1-2)
            local f_empty = lib.retain_with_notice("abcdef\nghijkl", 1, 1, "")
            local f_nl = lib.retain_with_notice("abcdef\nghijkl", 24, 1, "\n\n")
            local f_byte1 = lib.retain_with_notice("abcdef\nghijkl", 1, 1, "\n")
            local nl_lines = 0
            for _ in (f_nl .. "\n"):gmatch("([^\n]*)\n") do nl_lines = nl_lines + 1 end
            return r.is_error == true, #(r.content or ""), tostring(r.content or ""),
                type(f_empty) == "string" and #f_empty <= 1,
                type(f_nl) == "string" and #f_nl <= 24 and nl_lines <= 1,
                type(f_byte1) == "string" and #f_byte1 <= 1
            "#,
        )
        .await;
        h_tiny.shutdown().await;
        assert!(!is_err, "small retention budget must not raise tool error, got: {notice_prefix}");
        assert!(out_len > 0 && out_len <= 24, "retained output must fit budget <= 24 bytes: {out_len} ({notice_prefix:?})");
        assert!(empty_suffix_ok, "retain_with_notice must handle empty suffix without calling missing helpers");
        assert!(nl_suffix_ok, "retain_with_notice must enforce max_lines=1 and max_bytes on whitespace-only suffix");
        assert!(tiny_byte_ok, "retain_with_notice must stay within 1-byte budget on newline suffix");
    })
    .await;
}

/// #698: `tools:with_file_lock` must serialize case-variant path aliases on case-insensitive
/// volumes (including before the file exists), without collapsing distinct filenames on
/// case-sensitive volumes.
#[tokio::test]
async fn with_file_lock_serializes_case_insensitive_aliases_without_collapsing_case_sensitive() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;

        // 1. Independent FS case-sensitivity probe (do not use SUT's resolve_path as the oracle):
        // probe whether creating `CaseProbe.txt` makes `caseprobe.txt` exist via std::fs.
        let probe_upper = env.cwd.join("CaseProbe.txt");
        let probe_lower = env.cwd.join("caseprobe.txt");
        std::fs::write(&probe_upper, "probe").unwrap();
        let actual_fs_ci = probe_lower.exists();
        std::fs::remove_file(&probe_upper).unwrap();

        let existing_reg = env.cwd.join("ExistingReg.txt");
        std::fs::write(&existing_reg, "reg").unwrap();

        let (sut_ci_nonexistent, sut_ci_existing, cs_parallel_ok): (bool, bool, bool) = eval(
            &h,
            r#"
            local rp = mare.fs.resolve_path("CaseOne.txt")
            local rp_reg = mare.fs.resolve_path("ExistingReg.txt")
            local tx_a, rx_a = mare.task.channel()
            local release_a_tx, release_a_rx = mare.task.channel()
            local t1 = mare.task.spawn(function()
                T:with_file_lock({ "CaseOne.txt" }, function()
                    tx_a:send(true)
                    release_a_rx:recv()
                end)
            end)
            rx_a:recv()
            local t2 = mare.task.spawn(function()
                T:with_file_lock({ "caseone.txt" }, function() end)
            end)
            local b_finished_while_a_held = mare.task.timeout(150, function() t2:wait(); return true end) == true
            release_a_tx:send(true)
            t1:wait()
            if not b_finished_while_a_held then t2:wait() end
            return rp.case_insensitive == true, rp_reg.case_insensitive == true, b_finished_while_a_held
            "#,
        )
        .await;
        assert_eq!(
            sut_ci_nonexistent, actual_fs_ci,
            "resolve_path.case_insensitive must match independent OS FS probe"
        );
        assert_eq!(sut_ci_existing, actual_fs_ci, "existing regular file case_insensitive must match parent directory");
        if actual_fs_ci {
            assert!(!cs_parallel_ok, "case-insensitive volume must serialize CaseOne.txt and caseone.txt");
        } else {
            assert!(cs_parallel_ok, "case-sensitive volume must allow CaseOne.txt and caseone.txt concurrently");
        }

        // Unix FIFO must never block resolve_path (O_NONBLOCK | parent query), and Unix backslash filenames stay in cwd.
        #[cfg(unix)]
        {
            let fifo_path = env.cwd.join("case_probe.fifo");
            let status = std::process::Command::new("mkfifo").arg(&fifo_path).status().unwrap();
            assert!(status.success(), "mkfifo failed");
            let fifo_ci = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                eval::<bool>(&h, r#"return mare.fs.resolve_path("case_probe.fifo").case_insensitive == true"#),
            )
            .await
            .expect("resolve_path on a Unix FIFO must not block");
            assert_eq!(fifo_ci, actual_fs_ci);

            let backslash_lock_ok: bool = eval(
                &h,
                r#"
                local ok = pcall(function()
                    T:with_file_lock({ "dir\\name.txt" }, function() end)
                end)
                return ok
                "#,
            )
            .await;
            assert!(backslash_lock_ok, "with_file_lock on Unix must treat backslash as ordinary filename char");
        }

        // 2. When a volume reports case-insensitivity (including for a non-existent file),
        // `Foo.txt` and `foo.txt` MUST serialize in `with_file_lock`.
        let serialized_nonexistent: bool = eval(
            &h,
            r#"
            local orig_rp = mare.fs.resolve_path
            mare.fs.resolve_path = function(p, base)
                local r = orig_rp(p, base)
                r.case_insensitive = true
                return r
            end
            local entered_a, entered_b_during_a = false, false
            local tx_a, rx_a = mare.task.channel()
            local release_a_tx, release_a_rx = mare.task.channel()
            local t1 = mare.task.spawn(function()
                T:with_file_lock({ "NewAlias.txt" }, function()
                    entered_a = true
                    tx_a:send(true)
                    release_a_rx:recv()
                end)
            end)
            rx_a:recv()
            local t2 = mare.task.spawn(function()
                T:with_file_lock({ "newalias.txt" }, function()
                    entered_b_during_a = release_a_tx ~= nil and not release_a_done
                end)
            end)
            local raced = mare.task.timeout(100, function() t2:wait(); return true end) == true
            release_a_done = true
            release_a_tx:send(true)
            t1:wait()
            t2:wait()
            mare.fs.resolve_path = orig_rp
            return not raced and not entered_b_during_a
            "#,
        )
        .await;
        assert!(serialized_nonexistent, "case-insensitive volume must serialize non-existent case-variant paths");

        // 3. Also verify existing file aliases (`mare.fs.identity` + `mare.fs.realpath` returning
        // canonical spelling) serialize even if `resolve_path` is not marked case_insensitive.
        std::fs::write(env.cwd.join("ExistingAlias.txt"), "v1").unwrap();
        let serialized_existing: bool = eval(
            &h,
            r#"
            local orig_id = mare.fs.identity
            local orig_real = mare.fs.realpath
            local function norm(p)
                return p:gsub("existingalias%.txt$", "ExistingAlias.txt")
            end
            mare.fs.identity = function(p) return orig_id(norm(p)) end
            mare.fs.realpath = function(p) return orig_real(norm(p)) end
            local tx_a, rx_a = mare.task.channel()
            local release_a_tx, release_a_rx = mare.task.channel()
            local t1 = mare.task.spawn(function()
                T:with_file_lock({ "ExistingAlias.txt" }, function()
                    tx_a:send(true)
                    release_a_rx:recv()
                end)
            end)
            rx_a:recv()
            local t2 = mare.task.spawn(function()
                T:with_file_lock({ "existingalias.txt" }, function() end)
            end)
            local raced = mare.task.timeout(100, function() t2:wait(); return true end) == true
            release_a_tx:send(true)
            t1:wait()
            t2:wait()
            mare.fs.identity = orig_id
            mare.fs.realpath = orig_real
            return not raced
            "#,
        )
        .await;
        assert!(serialized_existing, "existing case-alias file must serialize via canonical path + identity");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn write_and_edit_onto_directory_report_directory_error_instead_of_concurrent_creation() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join("target-dir")).unwrap();
        let h = host(&env).await;
        let w = call(&h, "write", json!({ "path": "target-dir", "content": "hello" })).await;
        let wt = text(&w);
        assert_eq!(w["is_error"], true, "{w}");
        assert!(wt.contains("target is a directory"), "expected directory error on write: {wt}");
        assert!(!wt.contains("created by someone else"), "misleading concurrent creation error on dir write: {wt}");

        let e = call(&h, "edit", json!({ "path": "target-dir", "old_string": "a", "new_string": "b" })).await;
        let et = text(&e);
        assert_eq!(e["is_error"], true, "{e}");
        assert!(et.contains("target is a directory"), "expected directory error on edit: {et}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn ls_rejects_non_positive_limit_and_read_reports_past_eof_offset() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("two.txt"), "first\nsecond\n").unwrap();
        std::fs::write(env.cwd.join("empty.txt"), "").unwrap();
        let h = host(&env).await;

        for bad in [0, -1] {
            let r = call(&h, "ls", json!({ "limit": bad })).await;
            let t = text(&r);
            assert_eq!(r["is_error"], true, "ls limit={bad} must error: {r}");
            assert!(t.contains("positive integer"), "{t}");
        }

        let eof = call(&h, "read", json!({ "path": "two.txt", "offset": 50 })).await;
        let et = text(&eof);
        assert!(eof["is_error"] != true, "past-EOF read must not crash: {eof}");
        assert!(et.contains("past end of file") && et.contains("2 lines"), "expected EOF notice: {et}");

        let empty_ok = call(&h, "read", json!({ "path": "empty.txt" })).await;
        assert!(empty_ok["is_error"] != true, "{empty_ok}");
        assert_eq!(text(&empty_ok), "");

        let empty_eof = call(&h, "read", json!({ "path": "empty.txt", "offset": 2 })).await;
        assert!(empty_eof["is_error"] != true, "{empty_eof}");
        assert!(text(&empty_eof).contains("past end of file"), "{empty_eof}");

        h.shutdown().await;
    })
    .await;
}

/// #1038: explicit `limit` on `read` must be clamped to configured `plugins.tools.max_lines`.
#[tokio::test]
async fn read_clamps_explicit_limit_to_configured_max_lines() {
    local(async {
        let env = TestEnv::new().await;
        let body = (1..=12).map(|i| format!("line-{i:02}")).collect::<Vec<_>>().join("\n") + "\n";
        std::fs::write(env.cwd.join("many.txt"), body).unwrap();
        let h = env.host().no_session().config(json!({ "plugins": { "tools": { "max_lines": 5 } } })).build().await;
        expose(&h);

        let r = call(&h, "read", json!({ "path": "many.txt", "offset": 1, "limit": 10 })).await;
        assert!(r["is_error"] != true, "read failed: {r}");
        let content = text(&r);
        assert_eq!(r["details"]["lines"], 5, "explicit limit > max_lines must cap at 5 lines: {r}");
        assert!(content.contains("line-05"), "expected line 5 in capped output: {content}");
        assert!(!content.contains("line-06"), "line 6 must not appear when max_lines=5: {content}");
        assert!(
            content.contains("[lines 1-5 of 12; continue with offset=6]"),
            "expected continuation hint after clamped page: {content}"
        );

        let smaller = call(&h, "read", json!({ "path": "many.txt", "offset": 1, "limit": 3 })).await;
        assert!(smaller["is_error"] != true, "smaller limit read failed: {smaller}");
        assert_eq!(smaller["details"]["lines"], 3, "explicit limit <= max_lines must remain respected: {smaller}");
        assert!(text(&smaller).contains("[lines 1-3 of 12; continue with offset=4]"), "{smaller}");

        h.shutdown().await;
    })
    .await;
}

fn utf16_with_bom(text: &str, little_endian: bool) -> Vec<u8> {
    let mut raw = if little_endian { vec![0xff, 0xfe] } else { vec![0xfe, 0xff] };
    for unit in text.encode_utf16() {
        raw.extend_from_slice(&if little_endian { unit.to_le_bytes() } else { unit.to_be_bytes() });
    }
    raw
}

/// Text marked by a UTF-16 BOM (what Windows PowerShell 5.1 `>` writes) is read decoded, not
/// refused as binary. Ported from Kimi Code read.test.ts ("reads a UTF-16 LE file with BOM by
/// transcoding to UTF-8"; "a BOM-marked UTF-16 file whose content has no zero bytes").
#[tokio::test]
async fn read_decodes_text_with_a_utf16_bom() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("le.txt"), utf16_with_bom("hello\nworld\n", true)).unwrap();
        std::fs::write(env.cwd.join("be.txt"), utf16_with_bom("hello\nworld\n", false)).unwrap();
        // no zero byte at all: refused as invalid UTF-8 before
        std::fs::write(env.cwd.join("cjk.txt"), utf16_with_bom("你好世界", true)).unwrap();
        let h = host(&env).await;
        for path in ["le.txt", "be.txt"] {
            let r = call(&h, "read", json!({ "path": path })).await;
            assert!(r["is_error"] != true && text(&r) == "1\thello\n2\tworld", "{path}: {r}");
        }
        let r = call(&h, "read", json!({ "path": "cjk.txt" })).await;
        assert!(r["is_error"] != true && text(&r) == "1\t你好世界", "{r}");
        h.shutdown().await;
    })
    .await
}

/// Only a UTF-16 BOM opens the decoding path: malformed UTF-16 is not text, while a UTF-32
/// BOM, a NUL character after a UTF-16 BOM, or NUL bytes without a BOM stay binary.
#[tokio::test]
async fn read_refuses_malformed_utf16_and_keeps_other_nul_files_binary() {
    local(async {
        let env = TestEnv::new().await;
        let mut odd = utf16_with_bom("ab", true);
        odd.push(b'c');
        std::fs::write(env.cwd.join("odd.txt"), odd).unwrap();
        std::fs::write(env.cwd.join("utf32.txt"), b"\xff\xfe\0\0a\0\0\0").unwrap();
        std::fs::write(env.cwd.join("nul16.txt"), utf16_with_bom("a\0b", true)).unwrap();
        std::fs::write(env.cwd.join("nul.txt"), b"a\0b\n").unwrap();
        let h = host(&env).await;
        let r = call(&h, "read", json!({ "path": "odd.txt" })).await;
        assert!(r["is_error"] == true && r["error_code"] == "not_text", "{r}");
        for path in ["utf32.txt", "nul16.txt", "nul.txt"] {
            let r = call(&h, "read", json!({ "path": path })).await;
            assert!(r["is_error"] == true && r["error_code"] == "binary_file", "{path}: {r}");
        }
        h.shutdown().await;
    })
    .await
}

/// Once a UTF-16 file can be read, `write` and `edit` must not silently rewrite it as UTF-8.
#[tokio::test]
async fn write_and_edit_refuse_to_transcode_a_utf16_file() {
    local(async {
        let env = TestEnv::new().await;
        let raw = utf16_with_bom("keep\n", true);
        let path = env.cwd.join("out.txt");
        std::fs::write(&path, &raw).unwrap();
        let h = host(&env).await;
        let r = call(&h, "read", json!({ "path": "out.txt" })).await;
        assert!(r["is_error"] != true, "{r}");
        let w = call(&h, "write", json!({ "path": "out.txt", "content": "new\n" })).await;
        assert!(w["is_error"] == true && w["error_code"] == "fs_guard" && text(&w).contains("UTF-16LE"), "{w}");
        let e = call(&h, "edit", json!({ "path": "out.txt", "old_string": "keep", "new_string": "new" })).await;
        assert!(e["is_error"] == true && text(&e).contains("(not_text)"), "{e}");
        assert_eq!(std::fs::read(&path).unwrap(), raw, "the file is unchanged");
        h.shutdown().await;
    })
    .await
}
