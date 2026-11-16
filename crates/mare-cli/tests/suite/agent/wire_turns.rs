//! The agent loop against the real wires (`ScriptedModel`): what an interrupted turn leaves in
//! the history mare sends next, checked on the captured request per wire.

use crate::common::scripted::{Part, ScriptedModel, Step, Wire, tool_rounds};
use crate::common::*;
use serde_json::{Value, json};

fn three_calls() -> Vec<Part> {
    vec![
        Part::ToolCall { id: "call_1".into(), name: "slow_probe".into(), args: json!({}) },
        Part::ToolCall { id: "call_2".into(), name: "mark_probe".into(), args: json!({ "n": 2 }) },
        Part::ToolCall { id: "call_3".into(), name: "mark_probe".into(), args: json!({ "n": 3 }) },
    ]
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

/// Positive control for the probes above: a mark_probe call that does run records its `n`.
#[tokio::test]
async fn mark_probe_records_a_call_that_runs() {
    local(async {
        let mut env = TestEnv::new().await;
        let mock = ScriptedModel::start(
            Wire::Responses,
            vec![
                Step::Reply(vec![Part::ToolCall {
                    id: "call_m".into(),
                    name: "mark_probe".into(),
                    args: json!({ "n": 7 }),
                }]),
                Step::Reply(vec![Part::Text("marked it".into())]),
            ],
        )
        .await;
        let h = mock.host(&mut env, false).await;
        register_probes(&h).await;
        let res = h.prompt("mark", json!({})).await.unwrap();
        assert_eq!(res["text"], "marked it", "{res}");
        let ran: Vec<i64> = eval(&h, "return RAN").await;
        h.shutdown().await;
        assert_eq!(ran, [7], "the probe did not record the call's argument");
        mock.finish();
    })
    .await
}

/// Agent-loop corpus P0 #1: three calls in one turn, the user aborts while the first runs.
async fn abort_during_the_first_of_three_calls_answers_each_call_once(wire: Wire) {
    local(async {
        let mut env = TestEnv::new().await;
        let mock =
            ScriptedModel::start(wire, vec![Step::Reply(three_calls()), Step::Reply(vec![Part::Text("fine".into())])])
                .await;
        let h = mock.host(&mut env, false).await;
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

        let sent = mock.requests();
        assert_eq!(sent.len(), 2, "{wire}: {sent:?}");
        let body = sent[1].json();
        let rounds = tool_rounds(wire, &body);
        let names: Vec<&str> = rounds.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(names, ["slow_probe", "mark_probe", "mark_probe"], "{wire}: {rounds:?}");
        assert!(rounds[0].2.contains("cancelled"), "{wire}: the running call's result: {:?}", rounds[0].2);
        for (name, _, text) in &rounds[1..] {
            assert!(text.contains("Aborted"), "{wire}: {name}'s result does not say it was aborted: {text:?}");
        }
        mock.finish();
    })
    .await
}

/// Agent-loop corpus P0 #4: two steers arrive while a tool runs.
async fn two_steers_during_a_tool_follow_its_result_in_order(wire: Wire) {
    local(async {
        let mut env = TestEnv::new().await;
        let mock = ScriptedModel::start(
            wire,
            vec![
                Step::Reply(vec![Part::ToolCall { id: "call_g".into(), name: "gate_probe".into(), args: json!({}) }]),
                Step::Reply(vec![Part::Text("steered".into())]),
            ],
        )
        .await;
        let h = mock.host(&mut env, false).await;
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

        let sent = mock.requests();
        assert_eq!(sent.len(), 2, "{wire}: {sent:?}");
        let text = sent[1].json().to_string();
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
        mock.finish();
    })
    .await
}

/// Agent-loop corpus P0 #2: the user aborts while a tool runs, then follows up and resumes.
async fn abort_during_a_tool_then_follow_up_carries_its_output_and_one_marker(wire: Wire) {
    local(async {
        let mut env = TestEnv::new().await;
        let mock = ScriptedModel::start(
            wire,
            vec![
                Step::Reply(vec![Part::ToolCall { id: "call_s".into(), name: "slow_probe".into(), args: json!({}) }]),
                Step::Reply(vec![Part::Text("after".into())]),
                Step::Reply(vec![Part::Text("third answer".into())]),
            ],
        )
        .await;
        const MARKER: &str = "<turn_aborted>";
        let check = |body: &Value, what: &str| {
            let rounds = tool_rounds(wire, body);
            assert_eq!(rounds.len(), 1, "{wire} {what}: {rounds:?}");
            assert_eq!(rounds[0].0, "slow_probe", "{wire} {what}");
            assert!(rounds[0].2.contains("cancelled"), "{wire} {what}: the output must say so: {:?}", rounds[0].2);
            let text = body.to_string();
            assert_eq!(text.matches(MARKER).count(), 1, "{wire} {what}: the marker exactly once: {text}");
            assert_eq!(text.matches("and now?").count(), 1, "{wire} {what}: {text}");
            let (result, marker, follow) =
                (text.find(&rounds[0].2).unwrap(), text.find(MARKER).unwrap(), text.find("and now?").unwrap());
            assert!(result < marker && marker < follow, "{wire} {what}: output < marker < follow-up: {text}");
            rounds
        };

        let h = mock.host(&mut env, false).await;
        register_probes(&h).await;
        let run = {
            let h = h.clone();
            tokio::task::spawn_local(async move { h.prompt("go", json!({})).await.unwrap() })
        };
        wait_until(60, "the tool to start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return STARTED").await }
        })
        .await;
        h.abort().await.unwrap();
        h.abort().await.unwrap();
        let res = tokio::time::timeout(std::time::Duration::from_secs(10), run).await.unwrap().unwrap();
        assert_eq!(res["error"], "aborted", "{wire}: {res}");
        let next = h.prompt("and now?", json!({})).await.unwrap();
        assert_eq!(next["text"], "after", "{wire}: {next}");
        h.shutdown().await;

        let sent = mock.requests();
        assert_eq!(sent.len(), 2, "{wire}: {sent:?}");
        let before = check(&sent[1].json(), "follow-up");

        let h = mock.host(&mut env, true).await;
        register_probes(&h).await;
        let third = h.prompt("third", json!({})).await.unwrap();
        assert_eq!(third["text"], "third answer", "{wire}: {third}");
        h.shutdown().await;

        let all_reqs = mock.requests();
        assert_eq!(all_reqs.len(), 3, "{wire}: {all_reqs:?}");
        let after = check(&all_reqs[2].json(), "after --continue");
        assert_eq!(before, after, "{wire}: the resumed history changed the round");
        assert!(all_reqs[2].json().to_string().contains("after"), "{wire}: the follow-up answer is in the history");
        mock.finish();
    })
    .await
}

macro_rules! per_wire {
    ($scenario:ident: $($fn_name:ident => $wire:expr),+) => {
        mod $scenario {
            $(
                #[tokio::test]
                async fn $fn_name() {
                    super::$scenario($wire).await
                }
            )+
        }
    };
}

per_wire!(
    abort_during_the_first_of_three_calls_answers_each_call_once:
    responses => super::Wire::Responses,
    anthropic => super::Wire::Anthropic
);
per_wire!(
    two_steers_during_a_tool_follow_its_result_in_order:
    responses => super::Wire::Responses,
    anthropic => super::Wire::Anthropic
);
per_wire!(
    abort_during_a_tool_then_follow_up_carries_its_output_and_one_marker:
    responses => super::Wire::Responses,
    anthropic => super::Wire::Anthropic
);
