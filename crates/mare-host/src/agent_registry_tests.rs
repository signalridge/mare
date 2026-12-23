//! Unit tests for `agent_registry.rs`.

use super::*;

type DummyEntry = (
    AgentEntry,
    watch::Sender<Option<Result<serde_json::Value, crate::agent::ChildError>>>,
    mpsc::Receiver<SteerMessage>,
);

fn dummy_entry(id_num: u64, name: Option<&str>) -> DummyEntry {
    let (res_tx, res_rx) = watch::channel(None);
    let (steer_tx, steer_rx) = mpsc::channel(STEER_QUEUE_CAPACITY);
    let session_id = format!("child-{id_num}");
    let entry = AgentEntry {
        info: AgentInfo {
            subagent_id: session_id,
            agent_type: None,
            name: name.map(str::to_string),
            label: name.map(str::to_string),
            run_id: Some("run-1".into()),
            seq: Some(1),
            task: Some("test task".into()),
            parent_session_id: Some("sess-p".into()),
            status: AgentStatus::Running,
            started_at_ms: mare_shared::time::now_ms(),
            ended_at_ms: None,
            error: None,
            error_kind: None,
        },
        parent_session_epoch: Some("gen-p".into()),
        result_rx: res_rx,
        cancel: CancellationToken::new(),
        cancel_scope: None,
        inherits_parent_preset: false,
        steer: steer_tx,
        transcript_cmd: None,
        has_session_file: false,
        retained_messages: None,
        final_status: None,
        collected: false,
        resume_spec: None,
        resuming: false,
    };
    (entry, res_tx, steer_rx)
}

#[test]
fn duplicate_name_is_rejected_and_reservation_releases_on_drop() {
    let reg = AgentRegistry::default();
    let res1 = reg.reserve_name(Some("worker")).unwrap();
    assert!(reg.reserve_name(Some("worker")).is_err());
    drop(res1);
    let res2 = reg.reserve_name(Some("worker")).unwrap();
    let (entry, _, _) = dummy_entry(1, Some("worker"));
    reg.insert(res2, entry);
    assert!(reg.reserve_name(Some("worker")).is_err());
    assert_eq!(reg.get("worker").unwrap().subagent_id, "child-1");
    assert_eq!(reg.get("child-1").unwrap().subagent_id, "child-1");
    assert!(reg.get("1").is_none(), "numeric aliases must be removed");
    assert!(reg.get("agent-1").is_none(), "synthetic agent-N aliases must be removed");
}

#[tokio::test]
async fn wait_timeout_and_cancel_do_not_cancel_child_and_steer_delivers() {
    let reg = AgentRegistry::default();
    let res = reg.reserve_name(Some("alpha")).unwrap();
    let (entry, res_tx, mut steer_rx) = dummy_entry(7, Some("alpha"));
    let child_cancel = entry.cancel.clone();
    reg.insert(res, entry);

    // Timed out wait does not cancel child
    let timed = reg.wait("alpha", Some(5), None).await.unwrap();
    assert!(timed.timed_out);
    assert_eq!(timed.status, AgentStatus::Running);
    assert!(!child_cancel.is_cancelled());

    // Cancelled wait token does not cancel child and reports cancelled (not timed_out)
    let wait_tok = CancellationToken::new();
    wait_tok.cancel();
    let cancelled_wait = reg.wait("child-7", None, Some(wait_tok.clone())).await.unwrap();
    assert!(cancelled_wait.cancelled && !cancelled_wait.timed_out, "{cancelled_wait:?}");
    assert_eq!(cancelled_wait.status, AgentStatus::Running);
    assert!(!child_cancel.is_cancelled());

    // Simultaneous timeout_ms = 0 and cancelled wait token still reports cancelled
    let cancelled_zero = reg.wait("child-7", Some(0), Some(wait_tok)).await.unwrap();
    assert!(cancelled_zero.cancelled && !cancelled_zero.timed_out, "{cancelled_zero:?}");
    assert!(!child_cancel.is_cancelled());

    // Steer delivers
    assert!(reg.steer("alpha", "focus on tests".into()).unwrap());
    let delivered = steer_rx.recv().await.unwrap();
    assert_eq!((delivered.text.as_str(), delivered.source.as_deref()), ("focus on tests", None));

    // Completion delivers to wait
    res_tx.send(Some(Ok(serde_json::json!({"text": "done!", "usage": {"input": 10}})))).unwrap();
    reg.mark_finished("child-7", AgentStatus::Completed, None, None);
    let done = reg.wait("child-7", None, None).await.unwrap();
    assert!(!done.timed_out);
    assert_eq!(done.status, AgentStatus::Completed);
    assert_eq!(done.text.as_deref(), Some("done!"));
}

#[tokio::test]
async fn finished_entries_are_pruned_beyond_cap_while_running_stay() {
    let reg = AgentRegistry::default();
    // Insert one running agent that must never be pruned.
    let r0 = reg.reserve_name(Some("keeper")).unwrap();
    let (e0, _, _) = dummy_entry(1000, Some("keeper"));
    reg.insert(r0, e0);

    for i in 1..=(MAX_ENTRIES + 5) {
        let name = format!("w-{i}");
        let res = reg.reserve_name(Some(&name)).unwrap();
        let (entry, tx, _) = dummy_entry(i as u64, Some(&name));
        reg.insert(res, entry);
        let _ = tx.send(Some(Ok(serde_json::json!({ "text": format!("done-{i}") }))));
        reg.mark_finished(&format!("child-{i}"), AgentStatus::Completed, None, None);
        if i <= 5 {
            reg.wait(&format!("child-{i}"), Some(100), None).await.unwrap();
        }
    }

    let listed = reg.list();
    assert_eq!(listed.len(), MAX_ENTRIES + 1);
    assert!(reg.get("keeper").is_some(), "running entry must not be pruned");
    assert!(reg.get("w-1").is_none(), "oldest collected finished entry should be pruned");
    assert!(reg.reserve_name(Some("w-1")).is_ok(), "pruned name can be reused");
}

/// Item 5 (self-written): with >64 concurrent agents running, all 65 finishing before any
/// `subagent.wait` must still preserve the first (and last) uncollected result for `subagent.wait`.
#[tokio::test]
async fn concurrent_agents_above_cap_preserve_first_finisher_for_wait() {
    let reg = AgentRegistry::default();
    let total = MAX_ENTRIES + 1; // 65 concurrent agents
    let mut senders = Vec::with_capacity(total);
    for i in 1..=total {
        let name = format!("conc-{i}");
        let res = reg.reserve_name(Some(&name)).unwrap();
        let (entry, res_tx, _steer_rx) = dummy_entry(i as u64, Some(&name));
        reg.insert(res, entry);
        senders.push(res_tx);
    }
    assert_eq!(reg.list().len(), total);

    // All 65 agents finish before any `subagent.wait` is called.
    for (idx, tx) in senders.into_iter().enumerate() {
        let i = idx + 1;
        let id = format!("child-{i}");
        reg.mark_finished(&id, AgentStatus::Completed, None, None);
        tx.send(Some(Ok(serde_json::json!({ "text": format!("done-{i}") })))).unwrap();
    }

    assert!(reg.get("child-1").is_some(), "first uncollected finisher must not be pruned");
    let waited = reg.wait("child-1", Some(1000), None).await.unwrap();
    assert!(!waited.timed_out);
    assert_eq!(waited.status, AgentStatus::Completed);
    assert_eq!(waited.text.as_deref(), Some("done-1"));

    let waited_last = reg.wait(&format!("child-{total}"), Some(1000), None).await.unwrap();
    assert!(!waited_last.timed_out);
    assert_eq!(waited_last.status, AgentStatus::Completed);
    assert_eq!(waited_last.text.as_deref(), Some("done-65"));
}

#[tokio::test]
async fn steer_queue_enforces_capacity_rejects_full_recovers_on_drain_and_stops_on_cancel() {
    let reg = AgentRegistry::default();
    let res = reg.reserve_name(Some("worker")).unwrap();
    let (entry, _res_tx, mut steer_rx) = dummy_entry(10, Some("worker"));
    reg.insert(res, entry);

    for i in 0..64 {
        assert!(reg.steer("worker", format!("msg-{i}")).unwrap(), "expected steer {i} to succeed");
    }
    let full_err = reg.steer("worker", "overflow".into()).unwrap_err();
    assert!(full_err.contains("full"), "expected full-queue error, got: {full_err}");

    // Draining one message frees capacity for a subsequent steer.
    let drained = steer_rx.recv().await.unwrap();
    assert_eq!((drained.text.as_str(), drained.source.as_deref()), ("msg-0", None));
    assert!(reg.steer("worker", "recovered".into()).unwrap());

    // Dropping receiver (or cancelling/finishing) stops delivery without panicking or blocking.
    drop(steer_rx);
    assert!(!reg.steer("worker", "after-close".into()).unwrap());
}

#[tokio::test]
async fn zero_timeout_returns_immediately_when_running_and_filters_null_usage() {
    let reg = AgentRegistry::default();
    let res = reg.reserve_name(Some("z-worker")).unwrap();
    let (entry, res_tx, _steer_rx) = dummy_entry(11, Some("z-worker"));
    reg.insert(res, entry);

    let running = reg.wait("z-worker", Some(0), None).await.unwrap();
    assert!(running.timed_out);
    assert_eq!(running.status, AgentStatus::Running);

    reg.mark_finished("child-11", AgentStatus::Completed, None, None);
    res_tx.send(Some(Ok(serde_json::json!({ "text": "ok", "usage": null })))).unwrap();
    let done = reg.wait("z-worker", Some(0), None).await.unwrap();
    assert!(!done.timed_out);
    assert_eq!(done.status, AgentStatus::Completed);
    assert_eq!(done.usage, None, "null usage must be filtered to None");
}

#[tokio::test]
async fn uncollected_finished_entries_are_bounded_at_high_water_mark() {
    let reg = AgentRegistry::default();
    let total = 300usize;
    for i in 1..=total {
        let (entry, res_tx, _steer_rx) = dummy_entry(i as u64, None);
        let res = reg.reserve_name(None).unwrap();
        reg.insert(res, entry);
        let id = format!("child-{i}");
        reg.mark_finished(&id, AgentStatus::Completed, None, None);
        res_tx.send(Some(Ok(serde_json::json!({ "text": format!("payload-{i}") })))).unwrap();
    }
    let count = reg.list().len();
    assert!(count <= 256, "uncollected finished entries must be bounded by high-water cap (<= 256), got {count}");
    // Most recent uncollected entries remain retrievable.
    assert!(reg.get(&format!("child-{total}")).is_some());
}

#[tokio::test]
async fn wait_preserves_output_truncation_and_omits_when_false() {
    let reg = AgentRegistry::default();
    let res1 = reg.reserve_name(Some("trunc-worker")).unwrap();
    let (entry1, tx1, _steer1) = dummy_entry(21, Some("trunc-worker"));
    reg.insert(res1, entry1);
    reg.mark_finished("child-21", AgentStatus::Completed, None, None);
    tx1.send(Some(Ok(serde_json::json!({
        "text": "partial child output",
        "stop_reason": "length",
        "truncated": true
    }))))
    .unwrap();

    let waited = reg.wait("trunc-worker", Some(1000), None).await.unwrap();
    assert_eq!(waited.status, AgentStatus::Completed);
    assert_eq!(waited.text.as_deref(), Some("partial child output"));
    assert!(waited.truncated);
    assert_eq!(waited.stop_reason.as_deref(), Some("length"));
    let serialized = serde_json::to_value(&waited).unwrap();
    assert_eq!(serialized["truncated"], true);
    assert_eq!(serialized["stop_reason"], "length");

    let res2 = reg.reserve_name(Some("clean-worker")).unwrap();
    let (entry2, tx2, _steer2) = dummy_entry(22, Some("clean-worker"));
    reg.insert(res2, entry2);
    reg.mark_finished("child-22", AgentStatus::Completed, None, None);
    tx2.send(Some(Ok(serde_json::json!({
        "text": "full child output",
        "stop_reason": "stop"
    }))))
    .unwrap();

    let clean = reg.wait("clean-worker", Some(1000), None).await.unwrap();
    assert!(!clean.truncated);
    assert_eq!(clean.stop_reason.as_deref(), Some("stop"));
    let clean_json = serde_json::to_value(&clean).unwrap();
    assert!(clean_json.get("truncated").is_none(), "non-truncated wait result must omit truncated: {clean_json}");
}

#[tokio::test]
async fn wait_reports_host_failure_as_failed_even_after_scope_drain_cancelled_token() {
    // The runtime drains (cancels) the child scope before publishing its result, so the
    // shared cancel token is always cancelled by the time a failure reaches wait().
    for (num, finalized) in [(31, false), (32, true)] {
        let (reg, id) = insert_failed_child(num, finalized);
        let waited = reg.wait(&id, Some(1000), None).await.unwrap();
        assert_eq!(waited.status, AgentStatus::Failed, "{waited:?}");
        let err = waited.error.as_ref().expect("failure carries an error");
        assert_eq!((err.code.as_str(), err.message.as_str()), ("error", "provider exploded"));
        assert_eq!(waited.error_kind.as_deref(), Some("error"));
    }

    let reg = AgentRegistry::default();
    let res = reg.reserve_name(None).unwrap();
    let (entry, tx, _steer) = dummy_entry(33, None);
    entry.cancel.cancel();
    reg.insert(res, entry);
    tx.send(Some(Err(crate::agent::ChildError::Cancelled))).unwrap();
    let cancelled = reg.wait("child-33", Some(1000), None).await.unwrap();
    assert_eq!(cancelled.status, AgentStatus::Cancelled);
    assert_eq!(cancelled.error.as_ref().map(|e| e.code.as_str()), Some("cancelled"));
    assert_eq!(cancelled.error_kind.as_deref(), Some("aborted"));
}

fn insert_failed_child(num: u64, finalized: bool) -> (AgentRegistry, String) {
    let reg = AgentRegistry::default();
    let res = reg.reserve_name(None).unwrap();
    let (entry, tx, _steer) = dummy_entry(num, None);
    entry.cancel.cancel();
    reg.insert(res, entry);
    let id = format!("child-{num}");
    if finalized {
        reg.mark_finished(&id, AgentStatus::Failed, None, None);
    }
    tx.send(Some(Err(crate::agent::ChildError::Failed("provider exploded".into())))).unwrap();
    (reg, id)
}

#[test]
fn projected_public_name_preserves_original_uniqueness_and_unambiguous_lookup() {
    let reg = AgentRegistry::default();
    let res1 = reg.reserve_name(Some("  SECRET_NAME_1  ")).unwrap();
    let (entry1, _tx1, mut steer1) = dummy_entry(31, Some("[REDACTED]"));
    reg.insert(res1, entry1);

    // Duplicate original name (with or without whitespace) is rejected.
    assert!(reg.reserve_name(Some("SECRET_NAME_1")).is_err());
    // Duplicate projected public name is also rejected.
    assert!(reg.reserve_name(Some("[REDACTED]")).is_err());

    // A second distinct original name that also projects to `[REDACTED]` is admitted.
    let res2 = reg.reserve_name(Some("SECRET_NAME_2")).unwrap();
    let (entry2, _tx2, mut steer2) = dummy_entry(32, Some("[REDACTED]"));
    reg.insert(res2, entry2);
    assert!(reg.reserve_name(Some("SECRET_NAME_2")).is_err());

    // Lookup by original name or subagent_id resolves uniquely without ambiguity, while
    // lookup by the colliding public display name `[REDACTED]` must be refused.
    assert_eq!(reg.get("SECRET_NAME_1").unwrap().subagent_id, "child-31");
    assert_eq!(reg.get("SECRET_NAME_2").unwrap().subagent_id, "child-32");
    assert_eq!(reg.get("child-31").unwrap().subagent_id, "child-31");
    assert!(reg.get("[REDACTED]").is_none(), "ambiguous display name lookup must return None");
    assert!(reg.steer("[REDACTED]", "ambiguous".into()).is_err(), "ambiguous display name steer must fail");
    assert!(reg.cancel("[REDACTED]").is_err(), "ambiguous display name cancel must fail");
    assert!(reg.steer("SECRET_NAME_1", "ping-1".into()).unwrap());
    assert!(reg.steer("SECRET_NAME_2", "ping-2".into()).unwrap());
    assert_eq!(steer1.try_recv().unwrap().text, "ping-1");
    assert_eq!(steer2.try_recv().unwrap().text, "ping-2");
    assert!(reg.cancel("child-32").unwrap());
    assert!(reg.cancel("SECRET_NAME_1").unwrap());

    // `list()` exposes only the projected public `info.name`, never the raw lookup name.
    let listed = reg.list();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|info| info.name.as_deref() == Some("[REDACTED]")));
    let serialized = serde_json::to_string(&listed).unwrap();
    assert!(!serialized.contains("SECRET_NAME_1"));
    assert!(!serialized.contains("SECRET_NAME_2"));
}

#[test]
fn literal_reference_name_colliding_with_projected_name_requires_subagent_id() {
    let reg = AgentRegistry::default();
    // Child 1 is literally named "ref_alpha" (e.g. an opaque reference string).
    let res1 = reg.reserve_name(Some("ref_alpha")).unwrap();
    let (entry1, _tx1, mut steer1) = dummy_entry(41, Some("ref_alpha"));
    reg.insert(res1, entry1);

    // Child 2 is named "secret_alpha" which projects to "ref_alpha", so both list under "ref_alpha".
    let res2 = reg.reserve_name(Some("secret_alpha")).unwrap();
    let (entry2, _tx2, mut steer2) = dummy_entry(42, Some("ref_alpha"));
    reg.insert(res2, entry2);

    let listed = reg.list();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|info| info.name.as_deref() == Some("ref_alpha")));

    // Ambiguous name across private lookup_names and display info.name must be refused.
    assert!(reg.get("ref_alpha").is_none(), "ambiguous name lookup must return None");
    assert!(reg.steer("ref_alpha", "ambiguous".into()).is_err(), "ambiguous name steer must fail");
    assert!(reg.cancel("ref_alpha").is_err(), "ambiguous name cancel must fail");

    // Unique subagent_id (and unique uncollided original lookup name) still resolves uniquely.
    assert_eq!(reg.get("child-41").unwrap().subagent_id, "child-41");
    assert_eq!(reg.get("child-42").unwrap().subagent_id, "child-42");
    assert_eq!(reg.get("secret_alpha").unwrap().subagent_id, "child-42");

    assert!(reg.steer("child-41", "msg-1".into()).unwrap());
    assert!(reg.steer("child-42", "msg-2".into()).unwrap());
    assert_eq!(steer1.try_recv().unwrap().text, "msg-1");
    assert_eq!(steer2.try_recv().unwrap().text, "msg-2");

    assert!(reg.cancel("child-41").unwrap());
    assert!(reg.cancel("child-42").unwrap());
}

#[tokio::test]
async fn begin_resume_validates_state_commits_updates_and_rolls_back_on_drop() {
    let reg = AgentRegistry::default();
    assert!(matches!(reg.begin_resume("missing"), Err(BeginResumeError::Unknown)));

    let res = reg.reserve_name(Some("resumable")).unwrap();
    let (mut entry, res_tx1, _steer_rx1) = dummy_entry(51, Some("resumable"));
    entry.has_session_file = false;
    entry.resume_spec = Some(ResumeSpec {
        raw_spec: serde_json::json!({ "type": "general" }),
        cwd: std::path::PathBuf::from("/tmp"),
        transcript_path: None,
        last_model: Some("openai/gpt-5".into()),
        last_effort: Some("medium".into()),
    });
    reg.insert(res, entry);

    // Running subagents cannot be resumed.
    assert!(matches!(reg.begin_resume("resumable"), Err(BeginResumeError::Rejected(_))));

    // Failed / Cancelled subagents cannot be resumed.
    let r_fail = reg.reserve_name(Some("failed-one")).unwrap();
    let (e_fail, _, _) = dummy_entry(52, Some("failed-one"));
    reg.insert(r_fail, e_fail);
    reg.mark_finished(
        "child-52",
        AgentStatus::Failed,
        Some(mare_protocol::events::EventError { code: "failed".into(), message: "boom".into(), data: None }),
        None,
    );
    assert!(matches!(reg.begin_resume("failed-one"), Err(BeginResumeError::Rejected(_))));

    let r_canc = reg.reserve_name(Some("cancelled-one")).unwrap();
    let (e_canc, _, _) = dummy_entry(53, Some("cancelled-one"));
    reg.insert(r_canc, e_canc);
    reg.mark_finished("child-53", AgentStatus::Cancelled, None, None);
    assert!(matches!(reg.begin_resume("cancelled-one"), Err(BeginResumeError::Rejected(_))));

    // Complete child-51 and verify guard drop rollback, concurrent rejection, and commit.
    let _ = res_tx1.send(Some(Ok(serde_json::json!({ "text": "turn1" }))));
    reg.set_final_snapshot("child-51", Some(vec![serde_json::json!({ "role": "user", "content": "hi" })]), None);
    reg.mark_finished("child-51", AgentStatus::Completed, None, None);

    let (seed, guard) = reg.begin_resume("resumable").expect("completed entry should open for resume");
    assert_eq!(seed.id, "child-51");
    assert_eq!(seed.retained_messages.as_ref().map(Vec::len), Some(1));
    // Concurrent resume attempt while guard is held must be rejected.
    assert!(matches!(reg.begin_resume("child-51"), Err(BeginResumeError::Rejected(_))));
    // Dropping guard without commit rolls `resuming` back cleanly.
    drop(guard);

    let (_seed2, guard2) = reg.begin_resume("child-51").expect("dropped guard must release resuming flag");
    let (res_tx2, _res_rx2) = watch::channel(None);
    let (steer_tx2, _steer_rx2) = mpsc::channel(STEER_QUEUE_CAPACITY);
    let mut new_info = reg.get("child-51").unwrap();
    new_info.status = AgentStatus::Running;
    new_info.ended_at_ms = None;
    guard2.commit(
        new_info,
        _res_rx2,
        CancellationToken::new(),
        None,
        true,
        steer_tx2,
        None,
        ResumeSpec {
            raw_spec: serde_json::json!({ "type": "general" }),
            cwd: std::path::PathBuf::from("/tmp"),
            transcript_path: None,
            last_model: None,
            last_effort: None,
        },
    );
    assert_eq!(reg.get("child-51").unwrap().status, AgentStatus::Running);

    reg.update_resume_model("child-51", Some("anthropic/claude-4".into()), Some("high".into()));
    let _ = res_tx2.send(Some(Ok(serde_json::json!({ "text": "turn2" }))));
    reg.mark_finished("child-51", AgentStatus::Completed, None, None);
    let (seed3, _guard3) = reg.begin_resume("resumable").expect("second resume should succeed");
    assert_eq!(seed3.spec.last_model.as_deref(), Some("anthropic/claude-4"));
    assert_eq!(seed3.spec.last_effort.as_deref(), Some("high"));
}
