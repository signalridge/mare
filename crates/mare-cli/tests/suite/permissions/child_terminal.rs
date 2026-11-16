//! One terminal state per sub-agent approval: the parent decides between the answer and the
//! child's cancellation before any `tool/approval-result` listener sees either, then publishes
//! that one state completely (local observers, rule persistence, public event).
//!
//! Reference: dsh packages/core/tools/tests/tools.spec.ts:948 (caller cancellation overtaking an
//! approval yields one cancelled outcome and no dispatch) and Kimi Code packages/kap-server/test/
//! sessionEventBroadcaster.test.ts:1523 (an approval ends with exactly one result event); Codex
//! core/tests/suite/approvals.rs:2633 (a sub-agent's approved rule reaches the parent's store).
use super::*;

/// Observers record every origin result: a pausing listener (ahead of or behind the built-in
/// permissions listener) and a late recorder. The public `C:on` listener is the last thing the
/// parent publishes for an approval, so it bounds the wait for "all local results delivered".
const OBSERVE: &str = r#"
    SEEN = {}
    local function seen(who, ev)
        SEEN[#SEEN + 1] = { who = who, id = ev.child_approval_id, decision = ev.decision, source = ev.source }
    end
    ENTERED_TX, ENTERED_RX = mare.task.channel()
    RELEASE_TX, RELEASE_RX = mare.task.channel()
    PUBLIC_TX, PUBLIC_RX = mare.task.channel()
    C:on_local("tool/approval-result", function(ev)
        if ev.origin then
            seen("pauser", ev)
            if PAUSE_RESULT and ev.source ~= "cancelled" then
                PAUSE_RESULT = false
                ENTERED_TX:send(true)
                RELEASE_RX:recv()
            end
        end
    end, { priority = 200 })
    C:on_local("tool/approval-result", function(ev)
        if ev.origin then seen("recorder", ev) end
    end, { priority = -100 })
    C:on("tool/approval-result", function() PUBLIC_TX:send(true) end)
    function SPAWN(file)
        local script = {
            { tool_calls = {{ name = "bash", arguments = { command = "touch " .. file, sandbox_permissions = "write:" .. mare.cwd, justification = "write file" } }} },
            { text = "done" }
        }
        return mare.agent.spawn({
            prompt = "run",
            no_session = true,
            config = { model = "faux/echo", plugins = { ["provider-faux"] = { script_json = mare.json.encode(script) } } }
        })
    end
    function CANCEL_AND_WAIT(child)
        child:cancel()
        local ok, err = pcall(function() return child:wait() end)
        assert(not ok and tostring(err):find("cancelled", 1, true), "expected cancelled child, got: " .. tostring(err))
    end
    -- hang guard only: the parent publishes promptly once released
    function AWAIT_PUBLIC()
        assert(mare.task.timeout(15000, function() PUBLIC_RX:recv() end), "no public tool/approval-result")
    end
"#;

fn persisted_rules(env: &TestEnv) -> Vec<serde_json::Value> {
    let path = env.home.path().join("state/permissions.json");
    if !path.exists() {
        return vec![];
    }
    let json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    json.get("rules").and_then(|r| r.as_array()).cloned().unwrap_or_default()
}

/// Every observation, grouped: (who, id, decision, source).
async fn seen(h: &mare_host::Host) -> Vec<serde_json::Value> {
    let raw: String = eval(h, "return mare.json.encode(SEEN)").await;
    serde_json::from_str(&raw).unwrap()
}

fn one_terminal(seen: &[serde_json::Value]) -> (String, String) {
    let ids: std::collections::BTreeSet<_> = seen.iter().map(|s| s["id"].to_string()).collect();
    assert_eq!(ids.len(), 1, "one approval expected: {seen:?}");
    let states: std::collections::BTreeSet<_> = seen
        .iter()
        .map(|s| (s["decision"].as_str().unwrap().to_owned(), s["source"].as_str().unwrap().to_owned()))
        .collect();
    assert_eq!(states.len(), 1, "one approval id must publish exactly one terminal state: {seen:?}");
    for who in ["pauser", "recorder"] {
        assert_eq!(seen.iter().filter(|s| s["who"] == who).count(), 1, "{who} sees it exactly once: {seen:?}");
    }
    states.into_iter().next().unwrap()
}

/// Cancellation that lands while the parent is still asking (before any result is published)
/// wins: observers see only `cancelled`, and the remembered rule is never handed out.
#[tokio::test]
async fn cancellation_before_publication_wins_with_one_cancelled_result_and_no_rule() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .no_session()
            .config(json!({"plugins":{"permissions":{"enabled":true,"preset":"read-only"}}}))
            .build()
            .await;
        expose(&h);
        exec(&h, OBSERVE).await;
        exec(
            &h,
            r#"
            local asked_tx, asked_rx = mare.task.channel()
            local answer_tx, answer_rx = mare.task.channel()
            C:on("tool/approval-host", function(call, info, verdict)
                asked_tx:send(true)
                answer_rx:recv()
                return { decision = "allow", grant = "allow_amend", amendment = verdict and verdict.amendment or nil,
                    source = "user", human_approval = mare.crypto.random_hex(32) }
            end)
            local child = SPAWN("cancel-first.txt")
            asked_rx:recv()
            CANCEL_AND_WAIT(child)
            answer_tx:send(true)
            AWAIT_PUBLIC()
        "#,
        )
        .await;
        let seen = seen(&h).await;
        assert_eq!(one_terminal(&seen), ("deny".into(), "cancelled".into()));
        assert!(persisted_rules(&env).is_empty(), "a cancelled approval must not persist its rule");
        assert!(!env.cwd.join("cancel-first.txt").exists());
        h.shutdown().await;
    })
    .await
}

/// Once the answer is being published, a later cancellation does not re-judge it: every local
/// observer — including one still waiting on I/O when the child is cancelled — sees the same
/// single result, and a remembered rule the user approved is saved.
async fn result_published_first_is_the_only_terminal(
    grant: &str,
    file: &str,
) -> (String, String, Vec<serde_json::Value>) {
    let env = TestEnv::new().await;
    let h = env
        .host()
        .no_session()
        .config(json!({"plugins":{"permissions":{"enabled":true,"preset":"read-only"}}}))
        .build()
        .await;
    expose(&h);
    exec(&h, OBSERVE).await;
    exec(&h, &format!(r#"
        PAUSE_RESULT = true
        C:on("tool/approval-host", function(call, info, verdict)
            local answer = {{ decision = "allow", grant = "{grant}", source = "user", human_approval = mare.crypto.random_hex(32) }}
            if answer.grant == "allow_amend" then answer.amendment = verdict and verdict.amendment or nil end
            return answer
        end)
        local child = SPAWN("{file}")
        ENTERED_RX:recv()
        CANCEL_AND_WAIT(child)
        RELEASE_TX:send(true)
        AWAIT_PUBLIC()
    "#)).await;
    let seen = seen(&h).await;
    let (decision, source) = one_terminal(&seen);
    let rules = persisted_rules(&env);
    h.shutdown().await;
    (decision, source, rules)
}

#[tokio::test]
async fn result_published_before_cancellation_stays_the_only_terminal_and_saves_the_rule() {
    local(async {
        let (decision, _source, rules) =
            result_published_first_is_the_only_terminal("allow_amend", "amend-first.txt").await;
        assert_eq!(decision, "allow_amend");
        assert_eq!(rules.len(), 1, "the approved rule is saved even though the child was cancelled later: {rules:?}");

        let (decision, _source, rules) = result_published_first_is_the_only_terminal("allow", "allow-first.txt").await;
        assert_eq!(decision, "allow");
        assert!(rules.is_empty(), "a plain allow remembers nothing: {rules:?}");
    })
    .await
}
