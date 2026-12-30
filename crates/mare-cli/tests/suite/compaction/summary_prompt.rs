//! User-replaceable compaction summary policy (`compact.summary_prompt` and user-level `COMPACT.md`).
//! Ports Codex `codex-rs/core/tests/suite/compact.rs:1011` (`manual_compact_uses_custom_prompt`).

use super::*;

const CAPTURE_SUMMARY: &str = r#"
    SUMMARY_REQS = {}
    NOTICES = {}
    local orig = L:provider("faux").stream
    L:provider("faux").stream = function(req, sink)
        if req.purpose == "compact" then
            local last = req.messages[#req.messages]
            local text = ""
            for _, b in ipairs(last and last.content or {}) do
                if type(b) == "table" and type(b.text) == "string" then
                    text = text .. b.text
                end
            end
            SUMMARY_REQS[#SUMMARY_REQS + 1] = {
                system = req.system,
                instruction = text,
                purpose = req.purpose,
            }
            return {
                role = "assistant",
                stop_reason = "stop",
                content = { { type = "text", text = "Custom summary body with enough detail to be accepted." } },
                usage = { input = 100, output = 20, cache_read = 0, cache_write = 0 },
            }
        end
        return orig(req, sink)
    end
    C.cordis:on("host/notice", function(ev)
        if type(ev) == "table" and type(ev.text) == "string" and ev.text:find("COMPACT.md", 1, true) then
            NOTICES[#NOTICES + 1] = ev.text
        end
    end)
"#;

async fn setup_compact(env: &TestEnv, extra_cfg: serde_json::Value) -> std::sync::Arc<mare_host::Host> {
    let mut compact_cfg = json!({
        "auto": false,
        "keep_recent_tokens": 1,
        "recent_user_tokens": 0,
        "stages": ["local"],
    });
    if let (Some(dst), Some(src)) = (compact_cfg.as_object_mut(), extra_cfg.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let h = env
        .host()
        .builtins(&["compact", "usage"])
        .faux(json!([]))
        .config(json!({ "plugins": { "compact": compact_cfg } }))
        .no_session()
        .build()
        .await;
    expose(&h);
    global(&h, "L", h.service_table("llm").unwrap());
    global(&h, "K", h.service_table("compact").unwrap());
    exec(&h, CAPTURE_SUMMARY).await;
    h
}

/// Port of Codex `codex-rs/core/tests/suite/compact.rs:1011`:
/// user `COMPACT.md` replaces the built-in format and merge rules while keeping `SYSTEM`,
/// `<previous-summary>`, focus, and deterministic sections; project `.mare/COMPACT.md` is ignored;
/// deleting the file restores the built-in prompt on the next compaction without restart.
#[tokio::test]
async fn compact_md_replaces_policy_keeps_protocol_focus_and_deterministic_sections() {
    local(async {
        let env = TestEnv::new().await;
        let config_dir = env.config_dir();
        let user_path = config_dir.join("COMPACT.md");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(&user_path, "USER-CUSTOM-FORMAT: summarize as one short paragraph.").unwrap();

        let project_dir = env.cwd.join(".mare");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(project_dir.join("COMPACT.md"), "PROJECT-DECOY-MUST-NOT-LOAD").unwrap();

        let h = setup_compact(&env, json!({})).await;
        exec(
            &h,
            r#"C.cordis:provide("todo", {
                snapshot = function()
                    return {
                        todos = { { content = "Verify COMPACT.md override", status = "in_progress" } },
                    }
                end,
            })
            local msgs = {
                { role = "user", content = { { type = "text", text = "FIRST " .. string.rep("words ", 250) } } },
                { role = "assistant", content = { { type = "tool_call", id = "t1", name = "read", arguments = { path = "src/main.rs" } } } },
                { role = "tool_result", tool_call_id = "t1", name = "read", content = { { type = "text", text = string.rep("code ", 200) } } },
                { role = "assistant", content = { { type = "text", text = "read complete" } } },
                { role = "user", content = { { type = "text", text = "TAIL-USER" } } },
            }
            A:set_messages(msgs)"#,
        )
        .await;

        let (status1, inst1, summary1): (String, String, String) = eval(
            &h,
            r#"local r = K:run("keep migration ids")
            local text = ""
            for _, m in ipairs(A:list_messages().data) do
                if m.compaction then text = m.content[1].text end
            end
            return r.status, SUMMARY_REQS[1].instruction, text"#,
        )
        .await;
        assert_eq!(status1, "compacted");
        assert!(inst1.contains("You are a context summarization assistant."), "SYSTEM kept: {inst1}");
        assert!(inst1.contains("USER-CUSTOM-FORMAT"), "override applied: {inst1}");
        assert!(inst1.contains("Additional focus: keep migration ids"), "focus kept: {inst1}");
        assert!(!inst1.contains("## Goal"), "built-in format replaced: {inst1}");
        assert!(!inst1.contains("PROJECT-DECOY-MUST-NOT-LOAD"), "project COMPACT.md ignored: {inst1}");
        assert!(summary1.contains("## Current Todo List"), "todo section kept: {summary1}");
        assert!(summary1.contains("Verify COMPACT.md override"), "todo content kept: {summary1}");
        assert!(summary1.contains("<read-files>") && summary1.contains("src/main.rs"), "read-files kept: {summary1}");

        // Second compaction: incremental merge wraps previous summary and uses format-neutral UPDATE_LEAD.
        exec(
            &h,
            r#"SUMMARY_REQS = {}
            local msgs = A:list_messages().data
            msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "ack tail" } } }
            msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "SECOND " .. string.rep("words ", 250) } } }
            msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "second ack" } } }
            msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "TAIL-2" } } }
            A:set_messages(msgs)"#,
        )
        .await;
        let (status2, inst2): (String, String) = eval(
            &h,
            r#"local r = K:run()
            return r.status, SUMMARY_REQS[1].instruction"#,
        )
        .await;
        assert_eq!(status2, "compacted");
        assert!(inst2.contains("<previous-summary>") && inst2.contains("</previous-summary>"), "{inst2}");
        assert!(inst2.contains("USER-CUSTOM-FORMAT"), "override applied on merge: {inst2}");
        assert!(inst2.contains("Merge them into one updated summary"), "format-neutral UPDATE_LEAD used: {inst2}");
        assert!(!inst2.contains("## Goal"), "built-in format still replaced on merge: {inst2}");
        assert!(!inst2.contains("In Progress"), "built-in section merge rule replaced: {inst2}");

        // Delete COMPACT.md: next compaction restores built-in text without restarting.
        std::fs::remove_file(&user_path).unwrap();
        exec(
            &h,
            r#"SUMMARY_REQS = {}
            local msgs = A:list_messages().data
            msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "ack tail 2" } } }
            msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "THIRD " .. string.rep("words ", 250) } } }
            msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "third ack" } } }
            msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "TAIL-3" } } }
            A:set_messages(msgs)"#,
        )
        .await;
        let (status3, inst3): (String, String) = eval(
            &h,
            r#"local r = K:run()
            return r.status, SUMMARY_REQS[1].instruction"#,
        )
        .await;
        assert_eq!(status3, "compacted");
        assert!(inst3.contains("## Goal"), "built-in format restored after delete: {inst3}");
        assert!(!inst3.contains("USER-CUSTOM-FORMAT"), "deleted override gone: {inst3}");
        assert!(inst3.contains("<previous-summary>"), "incremental wrapper kept after restore: {inst3}");
        h.shutdown().await;
    })
    .await
}

/// Precedence: `compact.summary_prompt` wins over `COMPACT.md`, and `kernel/doctor` reports whichever replaces it.
#[tokio::test]
async fn summary_prompt_option_overrides_compact_md_and_doctor_reports_source() {
    local(async {
        let env = TestEnv::new().await;
        let config_dir = env.config_dir();
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("COMPACT.md"), "FILE-POLICY-SHOULD-LOSE").unwrap();

        let h_opt = setup_compact(&env, json!({ "summary_prompt": "OPTION-POLICY-WINS" })).await;
        exec(&h_opt, &long_history(3)).await;
        let (inst, doctor_opt): (String, String) = eval(
            &h_opt,
            r#"assert(K:run().status == "compacted")
            local checks = {}
            C.cordis.bus:emit("kernel/doctor", checks)
            local found = ""
            for _, c in ipairs(checks) do
                if c.name == "compaction summary prompt" then
                    found = (c.ok and "ok" or "bad") .. ":" .. (c.warn and "warn" or "nowarn") .. ":" .. tostring(c.detail)
                end
            end
            return SUMMARY_REQS[1].instruction, found"#,
        )
        .await;
        assert!(inst.contains("OPTION-POLICY-WINS"), "{inst}");
        assert!(!inst.contains("FILE-POLICY-SHOULD-LOSE"), "{inst}");
        assert!(doctor_opt.starts_with("ok:warn:replaced by") && doctor_opt.contains("summary_prompt"), "{doctor_opt}");
        h_opt.shutdown().await;

        let h_file = setup_compact(&env, json!({})).await;
        let doctor_file: String = eval(
            &h_file,
            r#"local checks = {}
            C.cordis.bus:emit("kernel/doctor", checks)
            for _, c in ipairs(checks) do
                if c.name == "compaction summary prompt" then
                    return (c.ok and "ok" or "bad") .. ":" .. (c.warn and "warn" or "nowarn") .. ":" .. tostring(c.detail)
                end
            end
            return """#,
        )
        .await;
        assert!(
            doctor_file.starts_with("ok:warn:replaced by") && doctor_file.contains("COMPACT.md"),
            "{doctor_file}"
        );
        h_file.shutdown().await;
    })
    .await
}

/// Empty, oversized (>256 KiB), and unreadable `COMPACT.md` fall back to built-in and warn once.
#[tokio::test]
async fn empty_oversized_and_unreadable_compact_md_fall_back_and_warn_once() {
    local(async {
        let env = TestEnv::new().await;
        let config_dir = env.config_dir();
        std::fs::create_dir_all(&config_dir).unwrap();
        let path = config_dir.join("COMPACT.md");
        let h = setup_compact(&env, json!({})).await;

        // 1. Empty / whitespace-only
        std::fs::write(&path, "   \n\t\n").unwrap();
        exec(&h, &long_history(3)).await;
        let (inst1, n1): (String, i64) = eval(
            &h,
            r#"SUMMARY_REQS = {}
            assert(K:run().status == "compacted")
            return SUMMARY_REQS[1].instruction, #NOTICES"#,
        )
        .await;
        assert!(inst1.contains("## Goal"), "empty COMPACT.md falls back: {inst1}");
        assert_eq!(n1, 1, "empty COMPACT.md warns once");

        exec(&h, &long_history(3)).await;
        let n1_repeat: i64 = eval(
            &h,
            r#"assert(K:run().status == "compacted")
            return #NOTICES"#,
        )
        .await;
        assert_eq!(n1_repeat, 1, "same empty COMPACT.md warning must not repeat");

        // 2. Oversized (> 256 KiB)
        std::fs::write(&path, "x".repeat(256 * 1024 + 16)).unwrap();
        exec(&h, &long_history(3)).await;
        let (inst2, n2, msg2): (String, i64, String) = eval(
            &h,
            r#"SUMMARY_REQS = {}
            assert(K:run().status == "compacted")
            return SUMMARY_REQS[1].instruction, #NOTICES, NOTICES[#NOTICES]"#,
        )
        .await;
        assert!(inst2.contains("## Goal"), "oversized COMPACT.md falls back");
        assert_eq!(n2, 2, "oversized COMPACT.md warns once");
        assert!(msg2.contains("exceeds") && msg2.contains("262144"), "{msg2}");

        exec(&h, &long_history(3)).await;
        let n2_repeat: i64 = eval(
            &h,
            r#"assert(K:run().status == "compacted")
            return #NOTICES"#,
        )
        .await;
        assert_eq!(n2_repeat, 2, "same oversized COMPACT.md warning must not repeat");

        // 3. Unreadable (directory at COMPACT.md path fails read on every OS)
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        exec(&h, &long_history(3)).await;
        let (inst3, n3, msg3): (String, i64, String) = eval(
            &h,
            r#"SUMMARY_REQS = {}
            assert(K:run().status == "compacted")
            return SUMMARY_REQS[1].instruction, #NOTICES, NOTICES[#NOTICES]"#,
        )
        .await;
        assert!(inst3.contains("## Goal"), "unreadable COMPACT.md falls back");
        assert_eq!(n3, 3, "unreadable COMPACT.md warns once");
        assert!(msg3.contains("could not be read"), "{msg3}");

        // Removing the bad entry clears the warning state.
        std::fs::remove_dir(&path).unwrap();
        exec(&h, &long_history(3)).await;
        let n4: i64 = eval(
            &h,
            r#"assert(K:run().status == "compacted")
            return #NOTICES"#,
        )
        .await;
        assert_eq!(n4, 3, "removing COMPACT.md produces no extra warning");
        h.shutdown().await;
    })
    .await
}

/// Background summary uses `COMPACT.md`; if `COMPACT.md` changes before adoption, the stale
/// summary is discarded and the local stage re-runs with the new prompt text.
#[tokio::test]
async fn background_summary_uses_custom_prompt_and_discards_when_changed() {
    local(async {
        let env = TestEnv::new().await;
        let config_dir = env.config_dir();
        std::fs::create_dir_all(&config_dir).unwrap();
        let path = config_dir.join("COMPACT.md");
        std::fs::write(&path, "BG-POLICY-V1").unwrap();

        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([]))
            .config(json!({
                "plugins": {
                    "compact": {
                        "auto": true,
                        "background": true,
                        "threshold_tokens": 120000,
                        "keep_recent_tokens": 1,
                        "recent_user_tokens": 0,
                        "stages": ["local"]
                    }
                }
            }))
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "K", h.service_table("compact").unwrap());
        exec(&h, CAPTURE_SUMMARY).await;
        exec(
            &h,
            r#"BG_START_DONE = false
            local orig = L:provider("faux").stream
            L:provider("faux").stream = function(req, sink)
                if req.purpose == "compact" then
                    local res = orig(req, sink)
                    BG_START_DONE = true
                    return res
                end
                return {
                    role = "assistant",
                    stop_reason = "stop",
                    content = { { type = "text", text = "reply" } },
                    usage = { input = 70000, output = 100, cache_read = 0, cache_write = 0 },
                }
            end"#,
        )
        .await;

        // First turn records valid provider usage at 70k (below limit - 60k? No, limit=120k, lead=60k -> 60k..120k!).
        h.prompt("turn 1", json!({})).await.unwrap();
        exec(&h, &long_history(3)).await;
        // Re-record provider usage on the current assistant message so background start has an anchor.
        exec(
            &h,
            r#"local msgs = A:list_messages().data
            local last = msgs[#msgs]
            last.usage = { input = 70000, output = 100, cache_read = 0, cache_write = 0 }
            C.cordis.bus:emit("item/completed", { item = { message = last } })
            local req = {
                model = L:current(),
                system = "",
                tools = {},
                messages = msgs,
            }
            K:prepare_request(req, msgs)"#,
        )
        .await;
        wait_until(WAIT_SECS, "background summary finished", || eval::<bool>(&h, "return #SUMMARY_REQS == 1")).await;
        let bg_inst: String = eval(&h, "return SUMMARY_REQS[1].instruction").await;
        assert!(bg_inst.contains("BG-POLICY-V1"), "background summary must use COMPACT.md: {bg_inst}");
        assert!(!bg_inst.contains("## Goal"), "{bg_inst}");

        // Change COMPACT.md before adoption: held V1 summary must not be reused.
        std::fs::write(&path, "BG-POLICY-V2").unwrap();
        exec(
            &h,
            r#"local msgs = A:list_messages().data
            msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = "BIG " .. string.rep("overflow ", 20000) } } }
            A:set_messages(msgs)
            local req = {
                model = L:current(),
                system = "",
                tools = {},
                messages = msgs,
            }
            local res = K:prepare_request(req, msgs)
            assert(res.compacted == true, "expected auto compaction to run")
            "#,
        )
        .await;
        let (count, adopted_inst): (i64, String) =
            eval(&h, "return #SUMMARY_REQS, SUMMARY_REQS[#SUMMARY_REQS].instruction").await;
        assert_eq!(count, 2, "stale V1 background summary must be skipped and re-summarized with V2");
        assert!(adopted_inst.contains("BG-POLICY-V2"), "new summary must use V2: {adopted_inst}");
        assert!(!adopted_inst.contains("BG-POLICY-V1"), "{adopted_inst}");
        h.shutdown().await;
    })
    .await
}
