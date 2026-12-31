//! Tests for #24 and #25: built-in `tasks` service, child metrics,
//! notification display=false, tool presentation suppression, replay, and workflow producer.

use super::*;

#[tokio::test]
async fn tasks_service_exists_and_tracks_child_metrics_and_hidden_notify() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("target.txt"), "hello\n").unwrap();
        let script = json!([
            { "tool_calls": [{ "name": "subagent", "arguments": { "prompt": "read target", "name": "metric-worker", "description": "read target file", "type": "explore", "wait": true } }] },
            { "text": "parent finished" },
            { "tool_calls": [{ "name": "read", "arguments": { "path": "target.txt" } }] },
            { "text": "child finished" }
        ]);
        let h = env
            .host()
            .builtins(&["subagent", "agents", "status"])
            .faux(script)
            .config(json!({ "agents": { "max_depth": 1 } }))
            .build()
            .await;
        expose(&h);
        let has_tasks: bool = eval(&h, "return C.cordis:get('tasks') ~= nil").await;
        assert!(has_tasks, "built-in tasks service must be available");

        // Verify agent:notify(..., { wake = true, display = false }) is accepted and marks note hidden.
        let hidden_ok: bool = eval(
            &h,
            r#"
            local a = C.cordis:get("agent")
            a:notify("hidden completion body", { wake = false, display = false })
            return true
            "#,
        )
        .await;
        assert!(hidden_ok);

        let res = h.prompt("run child", json!({})).await.unwrap();
        assert_eq!(res["text"], "parent finished");

        let (rec_count, status_ok, tools_n, agent_type, hidden_disp, has_renderer, debug_json): (usize, bool, i64, String, String, bool, String) = eval(
            &h,
            r#"
            local recs = S:list_records("subagent").data
            local end_rec
            for _, r in ipairs(recs) do
                if r.event == "end" then end_rec = r end
            end
            local msgs = A:list_messages().data
            local disps = {}
            for _, m in ipairs(msgs) do
                if m.notification and not m.context_disclosure then disps[#disps + 1] = tostring(m.display) end
            end
            return #recs,
                end_rec ~= nil and end_rec.status == "completed",
                tonumber(end_rec and end_rec.tool_count or -1),
                tostring(end_rec and end_rec.type or ""),
                table.concat(disps, ","),
                mare.ui.get_entry_renderer ~= nil and mare.ui.get_entry_renderer("subagent") ~= nil,
                mare.json.encode({ msgs = msgs, recs = recs })
            "#,
        )
        .await;
        assert!(rec_count >= 2 && status_ok, "foreground child must persist start/end subagent records: count={rec_count} {debug_json}");
        assert!(tools_n >= 1, "end record must include child tool_count >= 1, got {tools_n} {debug_json}");
        assert_eq!(agent_type, "explore", "end record must carry resolved child type {debug_json}");
        assert!(has_renderer, "subagent entry renderer must be registered");
        assert_eq!(hidden_disp, "false", "hidden notify must preserve display=false on delivered message: {debug_json}");

        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn pre_spawn_failure_failed_and_cancelled_tasks_reach_terminal_status() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "error": "boom-child", "retryable": false, "kind": "invalid_request" },
            { "text": "slow", "delay_ms": 5000 }
        ]);
        let h = env
            .host()
            .builtins(&["subagent", "agents", "status"])
            .faux(script)
            .config(json!({ "agents": { "max_depth": 1 } }))
            .build()
            .await;
        expose(&h);
        let wait_budget = mare_cli::testkit::scaled_test_timeout(std::time::Duration::from_secs(15));
        global(&h, "WAIT_TIMEOUT_MS", wait_budget.as_millis() as u64);

        let (pre_ok, err_wait_status): (bool, String) = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local ts = C.cordis:get("tasks")

            -- 1. Pre-spawn validation failure leaves 0 active tasks.
            local ok = pcall(function()
                svc:start({ prompt = "unknown", name = "bad-type", type = "nonexistent_type_xyz" })
            end)
            assert(not ok, "unknown subagent type must fail pre-spawn")
            assert(#ts:list({ include_finished = false }).data == 0, "failed pre-spawn must leave 0 active tasks")

            -- 2. Runtime provider failure reaches terminal status "failed".
            local err_c = svc:start({ prompt = "fail me", name = "err-worker" })
            local r_err = svc:wait(err_c.subagent_id, { timeout_ms = WAIT_TIMEOUT_MS })

            -- 3. Active child cancelled via mare.subagent.cancel reaches "cancelled".
            local can_c = svc:start({ prompt = "cancel me", name = "cancel-worker" })
            mare.subagent.cancel(can_c.subagent_id)
            return true, tostring(r_err.status)
            "#,
        )
        .await;
        assert!(pre_ok && err_wait_status == "failed", "err_wait_status={err_wait_status}");

        let deadline = std::time::Instant::now() + wait_budget;
        loop {
            let (active_n, statuses_json): (usize, String) = eval(
                &h,
                r#"
                local ts = C.cordis:get("tasks")
                local active = ts:list({ include_finished = false }).data
                local all = ts:list({ include_finished = true }).data
                local by_lbl = {}
                for _, t in ipairs(all) do
                    by_lbl[t.label] = t.status
                end
                return #active, mare.json.encode(by_lbl)
                "#,
            )
            .await;
            let parsed: serde_json::Value = serde_json::from_str(&statuses_json).unwrap();
            if active_n == 0 && parsed["err-worker"] == "failed" && parsed["cancel-worker"] == "cancelled" {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "tasks did not reach expected terminal status (active={active_n}): {statuses_json}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn burst_task_progress_updates_metrics_without_status_hooks() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["subagent", "agents", "status", "statusline"]).faux(json!([])).build().await;
        expose(&h);
        let ok: bool = eval(
            &h,
            r#"
            local ts = C.cordis:get("tasks")
            local status = C.cordis:get("status")
            local prog_events = 0
            local status_hooks_before = status and status.list_hooks and #status:list_hooks() or 0
            C.cordis:on("tasks/progress", function() prog_events = prog_events + 1 end)
            ts:register({ task_id = "burst-1", kind = "workflow", label = "burst", cancellable = false })
            for i = 1, 500 do
                ts:update({ task_id = "burst-1", last_action = "step " .. i, tool_count = i })
            end
            local status_hooks_after = status and status.list_hooks and #status:list_hooks() or 0
            local got = ts:get("burst-1")
            assert(got.tool_count == 500)
            assert(prog_events == 500)
            assert(status_hooks_after == status_hooks_before, "tasks/progress must not spawn status hooks")
            ts:finish("burst-1", "completed")
            return true
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn double_replay_unclosed_start_stale_epoch_and_mixed_notify() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("replay.jsonl", &[]);
        let h = env.host().builtins(&["subagent", "agents", "status"]).faux(json!([])).build().await;
        expose(&h);
        global(&h, "REPLAY_PATH", path.to_string_lossy().to_string());
        let ok: bool = eval(
            &h,
            r#"
            S:load({ path = REPLAY_PATH })
            local ts = C.cordis:get("tasks")
            local sid = S:info().session_id
            local epoch = S:info().session_epoch

            -- Stale epoch event must be ignored by store.
            C.cordis:emit("subagent/started", {
                subagent_id = "stale-sub",
                label = "stale-child",
                parent_session_id = sid,
                parent_session_epoch = "wrong-epoch",
            })
            assert(#ts:list({ include_finished = true }).data == 0, "stale epoch must be ignored")

            -- Unclosed `start` record plus mixed visible/hidden notifications in session reload.
            S:add_record("subagent", { event = "start", subagent_id = "orphan-1", label = "orphan-child", started_at_ms = 1000 })
            S:add_record("subagent", { event = "start", subagent_id = "eq-a", label = "eq-a", started_at_ms = 2000 })
            S:add_record("subagent", { event = "end", subagent_id = "eq-a", label = "eq-a", status = "completed", started_at_ms = 2000, ended_at_ms = 2100 })
            S:load({ path = REPLAY_PATH })
            S:load({ path = REPLAY_PATH })
            local recs = S:list_records("subagent").data
            assert(#recs >= 3, "double reload preserves records")

            -- Check mixed visible + hidden notification projection.
            local proj = require("mare_lib.transcript_projector")
            local vis = proj.notification_visible_text({ role = "user", notification = true, display_text = "Visible line", content = { { type = "text", text = "Visible line\nhidden detail" } } })
            local hid = proj.notification_visible_text({ role = "user", notification = true, display = false, content = { { type = "text", text = "Only hidden" } } })
            assert(vis == "Visible line", tostring(vis))
            assert(hid == nil, tostring(hid))
            assert(epoch ~= nil)
            return true
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn custom_workflow_binding_dispose_and_headless_print_vs_json_stderr() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(&["subagent", "agents", "status"]).faux(json!([])).build().await;
        expose(&h);
        let ok: bool = eval(
            &h,
            r#"
            local ts = C.cordis:get("tasks")
            local cancelled_id = nil
            local dispose_wf = ts:register({
                task_id = "wf-custom",
                kind = "workflow",
                label = "custom workflow",
                phase = "phase-1",
                cancellable = true,
                callbacks = {
                    cancel = function(id)
                        cancelled_id = id
                    end,
                },
            })
            assert(type(dispose_wf) == "function", "register returns dispose handle")
            assert(ts:get("wf-custom").task_id == "wf-custom")
            local child_sub = "bound-sub-1"
            C.cordis:emit("subagent/started", { subagent_id = child_sub, label = "member-sub", started_at_ms = 100 })
            -- Bind existing auto-registered subagent into workflow phase without leaving duplicate orphan.
            ts:register({
                task_id = "wf-member",
                parent_id = "wf-custom",
                kind = "subagent",
                label = "member-sub",
                phase = "phase-1",
                subagent_id = child_sub,
            })
            C.cordis:emit("subagent/progress", { subagent_id = child_sub, progress = { tool_count = 3, tokens = 120, last_action = "read a" } })
            local list = ts:list({ include_finished = true }).data
            assert(#list == 2, "auto subagent must merge cleanly into workflow member, got " .. #list)
            local parent_t = ts:get("wf-custom")
            assert(parent_t.metrics.tool_count == 3 and parent_t.metrics.tokens == 120)
            ts:finish("wf-member", "completed")
            -- Releasing dispose handle cancels an active registered workflow cleanly.
            dispose_wf()
            assert(ts:get("wf-custom").status == "cancelled")
            assert(cancelled_id == nil)
            return true
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;

        // Headless `-p` emits plain stderr progress/lifecycle markers while `--json` stays clean JSON on stdout without `[task]` spam on stderr.
        let faux_path = env.home.path().join("headless_tasks.json");
        std::fs::write(
            &faux_path,
            json!([
                { "tool_calls": [{ "name": "subagent", "arguments": { "prompt": "do work", "name": "headless-sub", "wait": true } }] },
                { "text": "headless-done" },
                { "text": "sub-done" }
            ])
            .to_string(),
        )
        .unwrap();
        let plain_out = mare_cmd()
            .args(["-p", "--model", "faux/echo", "--no-session", "run subagent"])
            .env("MARE_HOME", env.home.path())
            .env("MARE_FAUX_SCRIPT", &faux_path)
            .current_dir(&env.cwd)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(plain_out.status.success(), "{}", String::from_utf8_lossy(&plain_out.stderr));
        let plain_stderr = String::from_utf8_lossy(&plain_out.stderr);
        let plain_stdout = String::from_utf8_lossy(&plain_out.stdout);
        assert!(plain_stdout.contains("headless-done"), "plain stdout missing final reply:\n{plain_stdout}");
        assert!(
            plain_stderr.contains("headless-sub") || plain_stderr.contains("subagent"),
            "plain `-p` stderr should carry child lifecycle output:\n{plain_stderr}"
        );

        let json_out = mare_cmd()
            .args(["--json", "--model", "faux/echo", "--no-session", "run subagent"])
            .env("MARE_HOME", env.home.path())
            .env("MARE_FAUX_SCRIPT", &faux_path)
            .current_dir(&env.cwd)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(json_out.status.success(), "{}", String::from_utf8_lossy(&json_out.stderr));
        let json_stderr = String::from_utf8_lossy(&json_out.stderr);
        let json_stdout = String::from_utf8_lossy(&json_out.stdout);
        assert!(!json_stderr.contains("[task]"), "--json stderr must not leak plain `[task]` lines:\n{json_stderr}");
        let lines: Vec<&str> = json_stdout.lines().collect();
        assert!(
            lines.iter().all(|l| serde_json::from_str::<serde_json::Value>(l).is_ok()),
            "--json stdout must stay strict NDJSON:\n{json_stdout}"
        );
    })
    .await;
}

#[tokio::test]
async fn tasks_bridge_sanitization_manual_waiting_and_client_id_baseline_consume() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["subagent", "agents", "status"])
            .faux(json!([
                { "tool_calls": [{ "name": "bash", "arguments": { "command": "sleep 0.3" } }] },
                { "text": "after-steer-turn" }
            ]))
            .build()
            .await;
        expose(&h);
        let wait_timeout_ms = mare_cli::testkit::scaled_test_timeout(std::time::Duration::from_secs(15)).as_millis() as u64;
        global(&h, "WAIT_TIMEOUT_MS", wait_timeout_ms);
        let ok: bool = eval(
            &h,
            r#"
            local ts = C.cordis:get("tasks")
            assert(not pcall(require, "mare_lib.tasks_bridge"), "tasks_bridge singleton must be removed")
            local sub_id = "sub-bridge-1"
            C.cordis:emit("subagent/started", { subagent_id = sub_id, label = "bridge-worker" })
            ts:update({ task_id = "subagent:" .. sub_id, waiting = true, waiting_reason = "Manual wait" })

            local projected = ts:by_subagent(sub_id)
            assert(projected ~= nil and projected.waiting == true)
            for k, _ in pairs(projected) do
                assert(tostring(k):sub(1, 1) ~= "_", "tasks:by_subagent leaked private field: " .. tostring(k))
            end
            for _, row in ipairs(ts:all()) do
                for k, _ in pairs(row) do
                    assert(tostring(k):sub(1, 1) ~= "_", "tasks:all leaked private field: " .. tostring(k))
                end
            end

            -- tasks:counts() 3rd return (workflow_running) must also be whitelist-projected without `_`-fields.
            ts:register({ task_id = "wf-counts-1", kind = "workflow", label = "wf-counts" })
            ts:update({ task_id = "wf-counts-1", waiting = true, waiting_reason = "Manual wf wait" })
            local _, _, wf_proj = ts:counts()
            assert(wf_proj ~= nil and wf_proj.task_id == "wf-counts-1" and wf_proj.waiting == true)
            for k, _ in pairs(wf_proj) do
                assert(tostring(k):sub(1, 1) ~= "_", "tasks:counts leaked private field: " .. tostring(k))
            end
            ts:finish("wf-counts-1", "completed")

            -- Active child approval must keep derived waiting=true & approval reason across both
            -- manual waiting=false AND manual waiting=true + waiting_reason override attempts.
            C.cordis:emit("agent/child-approval", {
                request_id = "req-bridge-1",
                origin = { subagent_id = sub_id, label = "bridge-worker" },
            })
            ts:update({ task_id = "subagent:" .. sub_id, waiting = false })
            assert(ts:get("subagent:" .. sub_id).waiting == true, "active approval must keep waiting=true")
            assert(ts:get("subagent:" .. sub_id).waiting_reason == "Waiting for approval")
            ts:update({ task_id = "subagent:" .. sub_id, waiting = true, waiting_reason = "Manual override" })
            assert(
                ts:get("subagent:" .. sub_id).waiting_reason == "Waiting for approval",
                "active approval reason must take precedence over manual waiting_reason"
            )
            C.cordis:emit("pipeline/approval-decided", { child_approval_id = "req-bridge-1", decision = "allow" })
            assert(ts:get("subagent:" .. sub_id).waiting == true, "manual waiting preserved once active approval resolves")
            assert(ts:get("subagent:" .. sub_id).waiting_reason == "Manual override")
            ts:update({ task_id = "subagent:" .. sub_id, waiting = false })
            assert(ts:get("subagent:" .. sub_id).waiting == false, "clearing manual waiting clears waiting")

            -- client_id must survive agent:steer -> baseline_cut -> list_queue -> consume -> messages.
            local ag = C.cordis:get("agent")
            ag:prompt("kick turn", {})
            local t0 = mare.task.clock()
            while not ag:get().busy and (mare.task.clock() - t0) < WAIT_TIMEOUT_MS do
                mare.task.sleep(10)
            end
            assert(ag:get().busy, "agent turn must be active before steer")
            local accepted = ag:steer("steer-cid-check", { client_id = "cid-e2e-42" })
            assert(accepted and type(accepted.input_id) == "string" and accepted.client_id == "cid-e2e-42")
            local cut = ag:baseline_cut()
            assert(#cut.retained.queue.steer == 1, "expected 1 steer item in baseline_cut")
            assert(cut.retained.queue.steer[1].client_id == "cid-e2e-42", "baseline_cut dropped client_id")
            local ql = ag:list_queue().data
            assert(#ql == 1 and ql[1].client_id == "cid-e2e-42", "list_queue dropped client_id")
            ag:wait()
            local msgs = ag:messages()
            local found_cid = false
            for _, m in ipairs(msgs) do
                if m.role == "user" and m.client_id == "cid-e2e-42" then
                    found_cid = true
                end
            end
            assert(found_cid, "consumed steer message must preserve client_id into agent messages")
            return true
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await;
}
