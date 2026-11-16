//! The agent loop against the real wires (aimock, TEST-KIT design v2.1): what an interrupted
//! turn leaves in the history mare sends next, checked on the serialized request ([`Spy`],
//! `assert_tool_pairs`, `tool_round`), per wire.

use crate::common::aimock::{self, Aimock, fx};
use crate::common::*;
use serde_json::{Value, json};

/// The three calls the model makes in one turn: a slow one first, then two that would mark
/// themselves run.
fn three_calls(m: Value) -> Value {
    let call = |id: &str, name: &str, args: Value| json!({ "id": id, "name": name, "arguments": args.to_string() });
    json!({ "match": m, "response": { "toolCalls": [
        call("call_1", "slow_probe", json!({})),
        call("call_2", "mark_probe", json!({ "n": 2 })),
        call("call_3", "mark_probe", json!({ "n": 3 })),
    ] } })
}

async fn register_probes(h: &mare_host::Host) {
    exec(
        h,
        r#"STARTED, RAN = false, {}
           T:register(C, "slow_probe", { description = "slow", parameters = { type = "object" },
             execute = function() STARTED = true; mare.task.sleep(60000); return "slow done" end })
           T:register(C, "mark_probe", { description = "mark",
             parameters = { type = "object", properties = { n = { type = "number" } } },
             execute = function(args) RAN[#RAN + 1] = args.n or "no n"; return "marked" end })"#,
    )
    .await;
}

/// Positive control for the probes above: a mark_probe call that does run records its `n`
/// (so an empty RAN after an abort means the calls did not run, not that the probe is mute).
#[tokio::test]
async fn mark_probe_records_a_call_that_runs() {
    local(async {
        let mut env = TestEnv::new().await;
        let mock = Aimock::start();
        mock.fixtures(json!([
            fx::tool_call(
                json!({ "userMessage": "mark", "sequenceIndex": 0 }),
                "call_m",
                "mark_probe",
                json!({ "n": 7 })
            ),
            fx::text(json!({ "userMessage": "mark", "sequenceIndex": 1 }), "marked it"),
        ]))
        .await;
        let (h, spy) = aimock::agent_host(&mut env, &mock, "responses", false).await;
        register_probes(&h).await;
        let res = h.prompt("mark", json!({})).await.unwrap();
        assert_eq!(res["text"], "marked it", "{res}");
        let ran: Vec<i64> = eval(&h, "return RAN").await;
        h.shutdown().await;
        assert_eq!(ran, [7], "the probe did not record the call's argument");
        mock.finish("responses", spy.requests().len(), &[1, 1]).await;
    })
    .await
}

/// Agent-loop corpus P0 #1 (pi packages/agent/test/agent-loop.test.ts:1003; Kimi
/// agent-core-v2 toolExecutor.test.ts:848, :807): three calls in one turn, the user aborts while
/// the first runs. Every call id gets exactly one result, the running one says it was
/// cancelled, the calls that never started do not run and say they were aborted, and the next prompt's request carries all three pairs in
/// order — on the serialized request of each wire, not only in events.
async fn abort_during_the_first_of_three_calls_answers_each_call_once(wire: &str) {
    local(async {
        let mut env = TestEnv::new().await;
        let mock = Aimock::start();
        mock.fixtures(json!([
            three_calls(json!({ "userMessage": "run three" })),
            fx::text(json!({ "userMessage": "and now?" }), "fine"),
        ]))
        .await;
        let (h, spy) = aimock::agent_host(&mut env, &mock, wire, false).await;
        register_probes(&h).await;
        let run = {
            let h = h.clone();
            tokio::task::spawn_local(async move { h.prompt("run three", json!({})).await.unwrap() })
        };
        wait_until(60, "the first call to start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return STARTED").await }
        })
        .await;
        h.abort().await.unwrap();
        let res = tokio::time::timeout(std::time::Duration::from_secs(10), run).await.unwrap().unwrap();
        assert_eq!(res["error"], "aborted", "{wire}: {res}");
        let next = h.prompt("and now?", json!({})).await.unwrap();
        assert_eq!(next["text"], "fine", "{wire}: {next}");
        let ran: Vec<i64> = eval(&h, "return RAN").await;
        h.shutdown().await;
        assert!(ran.is_empty(), "{wire}: calls that never started ran: {ran:?}");

        let sent = spy.requests();
        assert_eq!(sent.len(), 2, "{wire}: {sent:?}");
        for req in &sent {
            aimock::assert_wire(wire, req);
        }
        let body = &sent[1]["json"];
        aimock::assert_tool_pairs(wire, body, &[]);
        let rounds = aimock::tool_round(wire, body);
        let names: Vec<&str> = rounds.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(names, ["slow_probe", "mark_probe", "mark_probe"], "{wire}: {rounds:?}");
        // the running call was cancelled; the two that never started say they were aborted
        assert!(rounds[0].2.contains("cancelled"), "{wire}: the running call's result: {:?}", rounds[0].2);
        for (name, _, text) in &rounds[1..] {
            assert!(text.contains("Aborted"), "{wire}: {name}'s result does not say it was aborted: {text:?}");
        }
        mock.finish(wire, sent.len(), &[1, 1]).await;
    })
    .await
}

/// Agent-loop corpus P0 #4 (Codex core/tests/suite/pending_input.rs:1927; dsh
/// packages/core/agent-loop/tests/loop.spec.ts:1146; pi packages/agent/test/agent-loop.test.ts:815):
/// two steers arrive while a tool runs. In the next request the tool's output is there exactly
/// once and comes before both steers (a steer between a call and its result splits the pair —
/// Anthropic refuses that with a 400), and the steers keep their order. The tool waits on a
/// barrier the test releases after both steers were accepted.
async fn two_steers_during_a_tool_follow_its_result_in_order(wire: &str) {
    local(async {
        let mut env = TestEnv::new().await;
        let mock = Aimock::start();
        mock.fixtures(json!([
            fx::tool_call(json!({ "userMessage": "start" }), "call_g", "gate_probe", json!({})),
            fx::text(json!({ "userMessage": "SECOND-STEER" }), "steered"),
        ]))
        .await;
        let (h, spy) = aimock::agent_host(&mut env, &mock, wire, false).await;
        exec(
            &h,
            r#"STARTED, RELEASE = false, false
               T:register(C, "gate_probe", { description = "gate", parameters = { type = "object" },
                 execute = function()
                   STARTED = true
                   while not RELEASE do mare.task.sleep(5) end
                   return "GATE-RESULT"
                 end })"#,
        )
        .await;
        let run = {
            let h = h.clone();
            tokio::task::spawn_local(async move { h.prompt("start", json!({})).await.unwrap() })
        };
        wait_until(60, "the tool to start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return STARTED").await }
        })
        .await;
        h.steer("FIRST-STEER").await.unwrap();
        h.steer("SECOND-STEER").await.unwrap();
        exec(&h, "RELEASE = true").await;
        let res = tokio::time::timeout(std::time::Duration::from_secs(30), run).await.unwrap().unwrap();
        assert_eq!(res["text"], "steered", "{wire}: {res}");
        h.shutdown().await;

        let sent = spy.requests();
        assert_eq!(sent.len(), 2, "{wire}: {sent:?}");
        for req in &sent {
            aimock::assert_wire(wire, req);
        }
        let body = &sent[1]["json"];
        aimock::assert_tool_pairs(wire, body, &[]);
        let text = body.to_string();
        let at = |needle: &str| {
            let hits: Vec<usize> = text.match_indices(needle).map(|(i, _)| i).collect();
            assert_eq!(hits.len(), 1, "{wire}: {needle} must be in the request exactly once: {text}");
            hits[0]
        };
        let (result, first, second) = (at("GATE-RESULT"), at("FIRST-STEER"), at("SECOND-STEER"));
        assert!(
            result < first && first < second,
            "{wire}: want tool result < first steer < second steer, got {result} / {first} / {second}: {text}"
        );
        mock.finish(wire, sent.len(), &[1, 1]).await;
    })
    .await
}

macro_rules! per_wire {
    ($scenario:ident: $($wire:ident),+) => {
        mod $scenario {
            $(
                #[tokio::test]
                async fn $wire() {
                    super::$scenario(stringify!($wire)).await
                }
            )+
        }
    };
}

per_wire!(abort_during_the_first_of_three_calls_answers_each_call_once: responses, anthropic);
per_wire!(two_steers_during_a_tool_follow_its_result_in_order: responses, anthropic);
