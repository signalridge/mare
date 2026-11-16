//! Model-step participants: `agent:step_participant` / `step_state` / `step_preview`, the
//! `agent/step-ready` admission vote, the atomic `agent/step-state` + disclosure commit, and the
//! `step_id` / `turn_id` carried by `agent/turn-start`.
//! Base: fix/fr1-batch2@ad93342b crates/mare-cli/tests/suite/fr1_batch2.rs:6
//! (step_participants_preview_and_commit_atomically). Scenarios also from dsh
//! packages/plan/plan-mode/tests/plan-mode.spec.ts:321 (state staged before the step starts),
//! :434 (a failed pre-step write is contained) and packages/context/time-context/tests/
//! time-context.spec.ts:167,211 (per-step durable context with turn / step identity).

use crate::common::*;
use serde_json::{Value, json};

#[tokio::test]
async fn step_participants_preview_and_commit_atomically() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "step-ok" }])).build().await;
        expose(&h);
        let result_json: String = eval(
            &h,
            r#"
            PREVIEWS, STARTS, REQUESTS = {}, {}, {}
            local rm_state = A:step_participant(C, "demo.state", function(prev, step)
                return { count = (prev and prev.count or 0) + 1, turn = step.turn_id }
            end)
            local rm_tx = A:step_participant(C, "demo.tx", function(prev, step)
                return {
                    state = { disclosed = (prev and prev.disclosed or 0) + 1 },
                    disclosures = { { source = "demo.tx", text = "step disclosure " .. tostring(step.step) } },
                }
            end, { output = "transaction" })
            C:on("agent/turn-start", function(ev)
                STARTS[#STARTS + 1] = { step_id = ev.step_id, turn_id = ev.turn_id, turn = ev.turn }
                local p, err = A:step_preview(C, "demo.state", ev.step_id)
                local bad, bad_err = A:step_preview(C, "demo.state", "wrong-step-id")
                PREVIEWS[#PREVIEWS + 1] = { preview = p, err = err, bad = bad, bad_err = bad_err }
            end)
            C:on("request/build", function(req)
                local seen = {}
                for _, m in ipairs(req.messages) do
                    if m.context_disclosure then
                        seen[#seen + 1] = { ns = m.context_disclosure.namespace, step_id = m.context_disclosure.step_id }
                    end
                end
                REQUESTS[#REQUESTS + 1] = { step_id = req.step_id, disclosures = seen }
            end)
            local res = A:prompt(C, "hello step")
            local st = A:step_state(C, "demo.state")
            local tx_st = A:step_state(C, "demo.tx")
            rm_state()
            rm_tx()
            local records = S:records(C, "agent/step-state")
            local disclosed_entries = 0
            for _, e in ipairs(S:entries(C)) do
                if e.type == "message" and e.message.context_disclosure then
                    disclosed_entries = disclosed_entries + 1
                end
            end
            return mare.json.encode({
                res_text = res.text,
                turn_id = res.turn_id,
                starts = STARTS,
                previews = PREVIEWS,
                requests = REQUESTS,
                state = st,
                tx_state = tx_st,
                msg_count = #A:messages(C),
                records = records,
                disclosed_entries = disclosed_entries,
            })
        "#,
        )
        .await;
        let r: Value = serde_json::from_str(&result_json).unwrap();
        assert_eq!(r["res_text"], "step-ok");
        // STEP-EVT: agent/turn-start carries the step and run identity.
        let step_id = r["starts"][0]["step_id"].as_str().expect("step_id on agent/turn-start");
        assert_eq!(r["starts"][0]["turn_id"], r["turn_id"]);
        assert_eq!(r["previews"][0]["preview"]["count"], 1);
        assert!(r["previews"][0]["err"].is_null());
        assert!(r["previews"][0]["bad"].is_null());
        assert_eq!(r["previews"][0]["bad_err"], "inactive step preview");
        // the request carries the step id and the step's disclosure
        assert_eq!(r["requests"][0]["step_id"], step_id);
        assert_eq!(r["requests"][0]["disclosures"], json!([{ "ns": "demo.tx", "step_id": step_id }]));
        assert_eq!(r["state"]["count"], 1);
        assert_eq!(r["tx_state"]["disclosed"], 1);
        assert_eq!(r["msg_count"], 3, "user + disclosure + assistant");
        // one durable step record and the disclosure as a session message
        let records = r["records"].as_array().unwrap();
        assert_eq!(records.len(), 1, "{r}");
        assert_eq!(records[0]["id"], step_id);
        assert_eq!(records[0]["states"]["demo.state"]["count"], 1);
        assert_eq!(r["disclosed_entries"], 1);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn step_ready_denial_stops_the_run_before_any_request() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "must-not-be-sent" }])).build().await;
        expose(&h);
        let result_json: String = eval(
            &h,
            r#"
            BUILT = 0
            C:on("agent/step-ready", function(ev)
                assert(type(ev.id) == "string" and ev.step == 1)
                return { decision = "deny", reason = "STEP_POLICY_REFUSAL" }
            end)
            C:on("request/build", function() BUILT = BUILT + 1 end)
            local res = A:prompt(C, "hello")
            return mare.json.encode({ error = res.error, built = BUILT,
                records = #S:records(C, "agent/step-state") })
        "#,
        )
        .await;
        let r: Value = serde_json::from_str(&result_json).unwrap();
        assert!(r["error"].as_str().unwrap_or("").contains("STEP_POLICY_REFUSAL"), "{r}");
        assert_eq!(r["built"], 0);
        assert_eq!(r["records"], 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn required_participant_failure_fails_the_step_and_defer_failure_does_not() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "deferred-ok" }])).build().await;
        expose(&h);
        let result_json: String = eval(
            &h,
            r#"
            BUILT = 0
            C:on("request/build", function() BUILT = BUILT + 1 end)
            local rm = A:step_participant(C, "demo.required", function() error("PREPARE_BROKE") end)
            local failed = A:prompt(C, "first")
            rm()
            local rm_defer = A:step_participant(C, "demo.defer", function() error("DEFER_BROKE") end,
                { failure_policy = "defer" })
            local rm_ok = A:step_participant(C, "demo.ok", function(prev) return { n = 1 } end)
            local ok = A:prompt(C, "second")
            rm_defer()
            rm_ok()
            return mare.json.encode({
                failed_error = failed.error, ok_text = ok.text, ok_error = ok.error, built = BUILT,
                ok_state = A:step_state(C, "demo.ok"), defer_state = A:step_state(C, "demo.defer"),
            })
        "#,
        )
        .await;
        let r: Value = serde_json::from_str(&result_json).unwrap();
        assert!(r["failed_error"].as_str().unwrap_or("").contains("PREPARE_BROKE"), "{r}");
        assert!(r["ok_error"].is_null(), "{r}");
        assert_eq!(r["ok_text"], "deferred-ok");
        assert_eq!(r["built"], 1, "only the second run reached the request");
        assert_eq!(r["ok_state"]["n"], 1);
        assert!(r["defer_state"].is_null());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn invalid_participant_registration_is_rejected() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        let ok: bool = eval(
            &h,
            r#"
            local function rejects(...)
                local ok = pcall(A.step_participant, A, C, ...)
                return not ok
            end
            local rm = A:step_participant(C, "dup", function() end)
            local result = rejects("dup", function() end)
                and rejects("", function() end)
                and rejects("x", "not a function")
                and rejects("y", function() end, { failure_policy = "maybe" })
                and rejects("z", function() end, { output = "stream" })
                and rejects("w", function() end, { unknown = true })
            rm()
            -- after removal the name is free again
            local rm2 = A:step_participant(C, "dup", function() end)
            rm2()
            return result
        "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await
}
