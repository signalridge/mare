//! Unit tests for `child_transcript.rs`.

use super::*;
use crate::test_utils::TempDir;

pub(super) struct GateWaiter {
    entered_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

pub(super) struct GateController {
    entered_rx: Option<tokio::sync::oneshot::Receiver<()>>,
    release_tx: Option<std::sync::mpsc::Sender<()>>,
}

impl GateWaiter {
    fn pause(&self) {
        if let Some(tx) = self.entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.release.lock().unwrap().take() {
            let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
        }
    }
}

impl GateController {
    fn new() -> (Self, Arc<GateWaiter>) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let controller = Self { entered_rx: Some(entered_rx), release_tx: Some(release_tx) };
        let waiter = Arc::new(GateWaiter {
            entered_tx: std::sync::Mutex::new(Some(entered_tx)),
            release: std::sync::Mutex::new(Some(release_rx)),
        });
        (controller, waiter)
    }

    async fn wait_entered(&mut self) {
        let rx = self.entered_rx.take().expect("GateController::wait_entered called more than once");
        tokio::time::timeout(std::time::Duration::from_secs(2), rx)
            .await
            .expect("timed out waiting for gate entry")
            .expect("gate sender dropped before pause");
    }

    fn release(&mut self) {
        if let Some(tx) = self.release_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for GateController {
    fn drop(&mut self) {
        self.release();
    }
}

pub(super) struct WorkerDoneGuard(Option<tokio::sync::oneshot::Sender<()>>);

impl Drop for WorkerDoneGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

pub(super) struct CreateRaceHook {
    before_create: Option<Arc<GateWaiter>>,
    after_create: Option<Arc<GateWaiter>>,
    after_publish: Option<Arc<GateWaiter>>,
    done_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl CreateRaceHook {
    pub(super) fn take_done_guard(&mut self) -> Option<WorkerDoneGuard> {
        self.done_tx.take().map(|tx| WorkerDoneGuard(Some(tx)))
    }
    pub(super) fn pause_before_create(&self) {
        if let Some(g) = &self.before_create {
            g.pause();
        }
    }
    pub(super) fn pause_after_create(&self) {
        if let Some(g) = &self.after_create {
            g.pause();
        }
    }
    pub(super) fn pause_after_publish(&self) {
        if let Some(g) = &self.after_publish {
            g.pause();
        }
    }
}

async fn wait_until_gone(path: &Path) {
    let lock_path = std::path::PathBuf::from(format!("{}.lock", path.display()));
    for _ in 0..200 {
        if !path.exists() && !lock_path.exists() {
            return;
        }
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("unpublished transcript files still exist: {} (lock={})", path.exists(), lock_path.exists());
}

#[tokio::test]
async fn create_from_prepared_async_drop_cleans_up_in_all_race_windows() {
    let dir = TempDir::new("mare-child-transcript-drop-test");
    let root = dir.path().to_str().unwrap();

    // Window 1: dropped while paused before `finish_create` -> never creates file.
    let (mut gate1, waiter1) = GateController::new();
    let (done_tx1, done_rx1) = tokio::sync::oneshot::channel();
    let prep1 = Transcript::prepare(root, "parent", dir.path(), &json!({}), None, None).unwrap();
    let path1 = prep1.path.clone();
    let hook1 = CreateRaceHook {
        before_create: Some(waiter1),
        after_create: None,
        after_publish: None,
        done_tx: Some(done_tx1),
    };
    let mut fut1 = Box::pin(Transcript::create_from_prepared_async_inner(prep1, Some(hook1)));
    tokio::select! {
        _ = &mut fut1 => panic!("should pause before create"),
        _ = gate1.wait_entered() => {}
    }
    drop(fut1);
    gate1.release();
    tokio::time::timeout(std::time::Duration::from_secs(2), done_rx1)
        .await
        .expect("timed out waiting for Window 1 worker exit")
        .expect("Window 1 worker done channel failed");
    assert!(!path1.exists(), "Window 1 must not create transcript file");
    assert!(
        !std::path::PathBuf::from(format!("{}.lock", path1.display())).exists(),
        "Window 1 must not create lock file"
    );

    // Window 2: dropped after `finish_create` created the file, before publishing `created` -> worker cleans up.
    let (mut gate2, waiter2) = GateController::new();
    let (done_tx2, done_rx2) = tokio::sync::oneshot::channel();
    let prep2 = Transcript::prepare(root, "parent", dir.path(), &json!({}), None, None).unwrap();
    let path2 = prep2.path.clone();
    let hook2 = CreateRaceHook {
        before_create: None,
        after_create: Some(waiter2),
        after_publish: None,
        done_tx: Some(done_tx2),
    };
    let mut fut2 = Box::pin(Transcript::create_from_prepared_async_inner(prep2, Some(hook2)));
    tokio::select! {
        _ = &mut fut2 => panic!("should pause after create"),
        _ = gate2.wait_entered() => {}
    }
    assert!(path2.exists(), "finish_create should have created file before pause");
    drop(fut2);
    gate2.release();
    tokio::time::timeout(std::time::Duration::from_secs(2), done_rx2)
        .await
        .expect("timed out waiting for Window 2 worker exit")
        .expect("Window 2 worker done channel failed");
    assert!(!path2.exists(), "Window 2 worker must delete unpublished file");
    assert!(
        !std::path::PathBuf::from(format!("{}.lock", path2.display())).exists(),
        "Window 2 worker must delete lock file"
    );

    // Window 3: dropped after `state.created = Some(transcript)` before outer future resumes -> guard Drop cleans up.
    let (mut gate3, waiter3) = GateController::new();
    let (done_tx3, done_rx3) = tokio::sync::oneshot::channel();
    let prep3 = Transcript::prepare(root, "parent", dir.path(), &json!({}), None, None).unwrap();
    let path3 = prep3.path.clone();
    let hook3 = CreateRaceHook {
        before_create: None,
        after_create: None,
        after_publish: Some(waiter3),
        done_tx: Some(done_tx3),
    };
    let mut fut3 = Box::pin(Transcript::create_from_prepared_async_inner(prep3, Some(hook3)));
    tokio::select! {
        _ = &mut fut3 => panic!("should pause after publish"),
        _ = gate3.wait_entered() => {}
    }
    assert!(path3.exists(), "created file should exist before drop");
    drop(fut3);
    gate3.release();
    tokio::time::timeout(std::time::Duration::from_secs(2), done_rx3)
        .await
        .expect("timed out waiting for Window 3 worker exit")
        .expect("Window 3 worker done channel failed");
    wait_until_gone(&path3).await;
}

#[tokio::test]
async fn discard_unpublished_closes_and_deletes_transcript_and_lock() {
    let dir = TempDir::new("mare-child-transcript-discard-test");
    let prep = Transcript::prepare(dir.path().to_str().unwrap(), "parent", dir.path(), &json!({}), None, None).unwrap();
    let path = prep.path.clone();
    let transcript = Transcript::create_from_prepared_async(prep).await.unwrap();
    assert!(path.exists());
    transcript.discard_unpublished().await.unwrap();
    assert!(!path.exists());
    assert!(!std::path::PathBuf::from(format!("{}.lock", path.display())).exists());
}

#[test]
fn forked_transcript_persists_the_snapshot_model_and_effort_before_messages() {
    let dir = TempDir::new("mare-child-transcript-test");
    let seed = crate::agent::ForkSeed {
        source_session_id: "parent".into(),
        source_leaf_entry_id: "leaf".into(),
        messages: vec![json!({"role":"user", "content":"inherited"})],
        completed_turn_ends: vec![std::num::NonZeroUsize::new(1).unwrap()],
        source_model: Some("faux/echo".into()),
        source_effort: Some("high".into()),
    };
    let transcript =
        Transcript::create(dir.path().to_str().unwrap(), "parent", dir.path(), &json!({}), Some(&seed), None).unwrap();
    let entries = transcript.inner.state.lock().unwrap().file.as_mut().unwrap().read_snapshot(None).unwrap();
    let (model_index, model) = entries
        .iter()
        .enumerate()
        .find(|(_, entry)| entry["type"] == "model")
        .expect("forked child must persist the snapshot model before its first response");
    assert_eq!(model["model"], "faux/echo");
    assert_eq!(model["effort"], "high");
    assert_eq!(model["at_entry_id"], false);
    assert!(model_index < entries.iter().position(|entry| entry["type"] == "message").unwrap());
}

#[test]
fn create_batches_header_state_and_forked_messages_with_parent_chain() {
    let dir = TempDir::new("mare-child-transcript-test");
    let spec = json!({
        "run_id": "run-1",
        "seq": 2,
        "name": "worker",
        "messages": [
            {"role": "user", "content": "one"},
            {"role": "assistant", "content": "two"}
        ]
    });
    let transcript =
        Transcript::create(dir.path().to_str().unwrap(), "parent-1", dir.path(), &spec, None, None).unwrap();
    assert_eq!(
        transcript.inner.state.lock().unwrap().file.as_ref().unwrap().durable_syncs(),
        1,
        "child transcript startup must batch header, state, and forked messages into one durable sync"
    );
    let path = dir.path().join("agents/run-1").join(format!("002-{}.jsonl", transcript.id));
    let entries = transcript.inner.state.lock().unwrap().file.as_mut().unwrap().read_snapshot(None).unwrap();
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[0]["type"], "session");
    assert_eq!(entries[1]["type"], "state");
    assert!(entries[1]["created_at_ms"].is_i64());
    assert_eq!(entries[2]["type"], "message");
    assert!(entries[2]["parent_entry_id"].is_null());
    assert!(entries[2]["created_at_ms"].is_i64());
    assert_eq!(entries[2]["message"]["content"], "one");
    assert_eq!(entries[3]["type"], "message");
    assert_eq!(entries[3]["parent_entry_id"], entries[2]["entry_id"]);
    assert_eq!(entries[3]["message"]["content"], "two");
    assert_eq!(transcript.inner.state.lock().unwrap().last.as_deref(), entries[3]["entry_id"].as_str());

    let three_id = transcript.append(json!({"role": "user", "content": "three"}), Some("ext-3".into())).unwrap();
    assert_eq!(three_id, "ext-3");
    assert!(transcript.append(json!({"role": "user", "content": "empty"}), Some(String::new())).is_err());
    assert!(transcript.append(json!({"role": "user", "content": "dup"}), Some("ext-3".into())).is_err());
    transcript.close(true).unwrap();

    let reopened = mare_store::read_fork_snapshot(&path, Some(&transcript.id)).unwrap();
    assert_eq!(reopened.len(), 7);
    assert_eq!(reopened[4]["entry_id"], "ext-3");
    assert_eq!(reopened[4]["parent_entry_id"], entries[3]["entry_id"]);
    assert_eq!(reopened[5]["kind"], "agent/run-end");
    assert_eq!(reopened[5]["data"]["leaf_entry_id"], "ext-3");
    assert_eq!(reopened[6]["type"], "state");
    assert_eq!(reopened[6]["state"], "closed");
    assert!(reopened[6]["created_at_ms"].is_i64());
}

#[test]
fn close_failure_omits_run_end_and_persists_closed_false_state() {
    let dir = TempDir::new("mare-child-transcript-fail-test");
    let spec = json!({
        "run_id": "run-fail",
        "seq": 1,
        "name": "worker",
        "messages": [
            {"role": "user", "content": "one"}
        ]
    });
    let transcript =
        Transcript::create(dir.path().to_str().unwrap(), "parent-1", dir.path(), &spec, None, None).unwrap();
    let path = dir.path().join("agents/run-fail").join(format!("001-{}.jsonl", transcript.id));
    transcript.close(false).unwrap();
    let reopened = mare_store::read_fork_snapshot(&path, Some(&transcript.id)).unwrap();
    assert!(
        !reopened.iter().any(|e| e["kind"] == "agent/run-end"),
        "failed run close must omit agent/run-end: {reopened:?}"
    );
    let last = reopened.last().unwrap();
    assert_eq!(last["type"], "state");
    assert_eq!(last["state"], "closed");
    assert_eq!(last["ok"], false);
}

#[test]
fn prepare_projects_user_fields_and_message_keys_without_mutating_schema_or_dir() {
    let dir = TempDir::new("mare-child-transcript-proj-test");
    let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let redact = |s: &str| {
        s.replace("session", "[REDACT_SESS]")
            .replace("role", "[REDACT_ROLE]")
            .replace("RUN_SECRET_42", "[REDACT_RUN]")
            .replace("KEY_SECRET_99", "[REDACT_KEY]")
            .replace("CWD_SECRET_77", "[REDACT_CWD]")
            .replace("MODEL_SECRET_88", "[REDACT_MODEL]")
            .replace("EFFORT_SECRET_99", "[REDACT_EFFORT]")
    };
    let projector = mare_shared::wire_projection::WireProjector::new(
        active,
        Arc::new(move |v| {
            if let Some(s) = v.as_str().map(str::to_owned) {
                *v = Json::String(redact(&s));
            }
        }),
        Arc::new(redact),
        Arc::new(move |b| redact(&String::from_utf8_lossy(b)).into_bytes()),
        Arc::new(|| panic!("byte stream unused")),
    );
    let secret_cwd = dir.path().join("CWD_SECRET_77");
    let spec = json!({
        "run_id": "RUN_SECRET_42",
        "seq": 3,
        "name": "session-worker",
        "agent_type": "session",
        "phase": "session",
        "description": "task session",
        "messages": [
            {
                "role": "user",
                "KEY_SECRET_99": "val-KEY_SECRET_99",
                "content": [
                    { "type": "text", "text": "hello session role" },
                    { "type": "tool_use", "id": "t1", "name": "role", "input": { "role": "inner-role" } }
                ]
            },
            {"role": "assistant", "content": "done"}
        ]
    });
    let seed = crate::agent::ForkSeed {
        source_session_id: "parent-session".into(),
        source_leaf_entry_id: "leaf-1".into(),
        messages: spec["messages"].as_array().unwrap().clone(),
        completed_turn_ends: vec![std::num::NonZeroUsize::new(2).unwrap()],
        source_model: Some("openai/MODEL_SECRET_88".into()),
        source_effort: Some("EFFORT_SECRET_99".into()),
    };
    let transcript = Transcript::create(
        dir.path().to_str().unwrap(),
        "parent-session",
        &secret_cwd,
        &spec,
        Some(&seed),
        Some(&projector),
    )
    .unwrap();
    let sibling_spec = json!({
        "run_id": "RUN_SECRET_42",
        "seq": 4,
        "name": "sibling-worker",
    });
    let sibling = Transcript::create(
        dir.path().to_str().unwrap(),
        "parent-session",
        &secret_cwd,
        &sibling_spec,
        None,
        Some(&projector),
    )
    .unwrap();

    let rel = transcript.path().strip_prefix(dir.path()).unwrap().to_string_lossy().replace('\\', "/");
    let sib_rel = sibling.path().strip_prefix(dir.path()).unwrap().to_string_lossy().replace('\\', "/");
    assert!(!rel.contains("RUN_SECRET_42"), "raw run_id secret leaked into disk path: {rel}");
    assert!(rel.starts_with("agents/run-"), "expected deterministic run-<hex> directory: {rel}");
    assert_eq!(
        transcript.path().parent().unwrap(),
        sibling.path().parent().unwrap(),
        "sibling children of the same run_id must share one secret-free directory: {rel} vs {sib_rel}"
    );

    let disk = std::fs::read_to_string(transcript.path()).unwrap();
    assert!(!disk.contains("RUN_SECRET_42"), "raw run_id leaked on disk: {disk}");
    assert!(!disk.contains("KEY_SECRET_99"), "raw message key/value leaked on disk: {disk}");
    assert!(!disk.contains("CWD_SECRET_77"), "raw cwd leaked on disk: {disk}");
    assert!(!disk.contains("MODEL_SECRET_88"), "raw source_model leaked on disk: {disk}");
    assert!(!disk.contains("EFFORT_SECRET_99"), "raw source_effort leaked on disk: {disk}");

    let entries = mare_store::read_fork_snapshot(transcript.path(), Some(&transcript.id)).unwrap();
    assert_eq!(entries[0]["type"], "session", "header type must stay structural: {:?}", entries[0]);
    assert_eq!(entries[0]["parent_session_id"], "parent-session");
    assert_eq!(entries[0]["run_id"], "[REDACT_RUN]");
    assert!(entries[0]["cwd"].as_str().is_some_and(|s| s.ends_with("[REDACT_CWD]")), "{:?}", entries[0]);
    assert_eq!(entries[0]["label"], "[REDACT_SESS]-worker");
    assert_eq!(entries[0]["meta"]["type"], "[REDACT_SESS]");
    assert_eq!(entries[0]["meta"]["phase"], "[REDACT_SESS]");
    assert_eq!(entries[0]["meta"]["task"], "task [REDACT_SESS]");

    let model_rec = entries.iter().find(|e| e["type"] == "model").expect("fork model record");
    assert_eq!(model_rec["model"], "openai/[REDACT_MODEL]");
    assert_eq!(model_rec["effort"], "[REDACT_EFFORT]");

    let msg0 = entries.iter().find(|e| e["type"] == "message").expect("first message");
    assert_eq!(msg0["message"]["role"], "user");
    assert_eq!(msg0["message"]["[REDACT_KEY]"], "val-[REDACT_KEY]");
    assert!(msg0["message"].get("KEY_SECRET_99").is_none());
    assert_eq!(msg0["message"]["content"][0]["type"], "text");
    assert_eq!(msg0["message"]["content"][0]["text"], "hello [REDACT_SESS] [REDACT_ROLE]");
    assert_eq!(msg0["message"]["content"][1]["type"], "tool_use");
    assert_eq!(msg0["message"]["content"][1]["name"], "[REDACT_ROLE]");
    assert_eq!(msg0["message"]["content"][1]["input"]["[REDACT_ROLE]"], "inner-[REDACT_ROLE]");
    assert!(msg0["message"]["content"][1]["input"].get("role").is_none());
}

#[tokio::test]
async fn install_rejects_sensitive_external_entry_id_before_append() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = TempDir::new("mare-child-transcript-ext-id-test");
            let host = crate::Host::new(crate::HostOptions {
                cwd: dir.path().to_path_buf(),
                mode: crate::Mode::Print,
                config: json!({}),
                load_init: false,
                project_trusted: false,
                args: json!({}),
                no_user_plugins: true,
            })
            .await
            .unwrap();

            let transcript =
                Transcript::create(dir.path().to_str().unwrap(), "parent-1", dir.path(), &json!({}), None, None)
                    .unwrap();
            let transcript_path = transcript.path().to_path_buf();
            let transcript_id = transcript.id.clone();
            install(&host, transcript.clone()).unwrap();

            let session_tbl =
                host.service_table(mare_shared::SESSION_SERVICE_NAME).expect("session service table must exist");
            host.lua().globals().set("test_session", session_tbl).unwrap();
            host.lua()
                .load(r#"_G.KEEP_ENTRY_SECRET = assert(mare.projection.register("ENTRY_SECRET_1"))"#)
                .exec()
                .unwrap();

            let persist_fn: mlua::Function = host.lua().load("return test_session.persist_message").eval().unwrap();
            let bad_err = persist_fn
                .call_async::<mlua::Value>(
                    host.lua()
                        .load(
                            r#"return {
                                    entry_id = "ext-ENTRY_SECRET_1-bad",
                                    message = { role = "user", content = "should not persist" }
                                }"#,
                        )
                        .eval::<mlua::Value>()
                        .unwrap(),
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(
                bad_err.contains("child transcript entry id cannot contain sensitive values"),
                "unexpected error: {bad_err}"
            );

            let ok_id_1: String = persist_fn
                .call_async(
                    host.lua()
                        .load(
                            r#"return {
                                    entry_id = "safe-ext-1",
                                    message = { role = "user", content = "first accepted" }
                                }"#,
                        )
                        .eval::<mlua::Value>()
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(ok_id_1, "safe-ext-1");

            let ok_id_2: String = persist_fn
                .call_async(
                    host.lua()
                        .load(
                            r#"return {
                                    entry_id = "safe-ext-2",
                                    message = { role = "assistant", content = "second accepted" }
                                }"#,
                        )
                        .eval::<mlua::Value>()
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(ok_id_2, "safe-ext-2");

            transcript.close_async(true).await.unwrap();
            let disk = std::fs::read_to_string(&transcript_path).unwrap();
            assert!(!disk.contains("ENTRY_SECRET_1"), "rejected external entry_id leaked to disk:\n{disk}");

            let entries = mare_store::read_fork_snapshot(&transcript_path, Some(&transcript_id)).unwrap();
            let messages: Vec<_> = entries.iter().filter(|e| e["type"] == "message").collect();
            assert_eq!(messages.len(), 2, "only the 2 accepted messages should persist: {messages:?}");
            assert_eq!(messages[0]["entry_id"], "safe-ext-1");
            assert!(messages[0]["parent_entry_id"].is_null());
            assert_eq!(messages[1]["entry_id"], "safe-ext-2");
            assert_eq!(messages[1]["parent_entry_id"], "safe-ext-1");

            host.shutdown().await;
        })
        .await;
}

#[test]
fn prepare_checks_complete_relative_path_and_falls_back_or_fails_closed() {
    let dir = TempDir::new("mare-child-transcript-rel-path-test");
    let root = dir.path().to_str().unwrap();

    let make_proj = |secrets: &[&str]| {
        let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let list: Vec<(String, String)> =
            secrets.iter().enumerate().map(|(i, s)| ((*s).to_string(), format!("[R{i}]"))).collect();
        let list_str = list.clone();
        let list_json = list.clone();
        let list_bytes = list;
        mare_shared::wire_projection::WireProjector::new(
            active,
            Arc::new(move |v| {
                if let Some(s) = v.as_str().map(str::to_owned) {
                    let mut out = s;
                    for (raw, rep) in &list_json {
                        out = out.replace(raw, rep);
                    }
                    *v = Json::String(out);
                }
            }),
            Arc::new(move |input| {
                let mut out = input.to_owned();
                for (raw, rep) in &list_str {
                    out = out.replace(raw, rep);
                }
                out
            }),
            Arc::new(move |bytes| {
                let mut out = String::from_utf8_lossy(bytes).into_owned();
                for (raw, rep) in &list_bytes {
                    out = out.replace(raw, rep);
                }
                out.into_bytes()
            }),
            Arc::new(|| panic!("byte stream unused")),
        )
    };

    // 1. Registered secret spanning "agents/<run_id>" hashes dir_run into run-<hex16> deterministically.
    let p_span = make_proj(&["agents/rel_span_run"]);
    let spec_span = json!({ "run_id": "rel_span_run", "seq": 1 });
    let prep1 = Transcript::prepare(root, "parent-1", dir.path(), &spec_span, None, Some(&p_span)).unwrap();
    let prep2 = Transcript::prepare(root, "parent-1", dir.path(), &spec_span, None, Some(&p_span)).unwrap();
    let rel1 = prep1.path.strip_prefix(dir.path()).unwrap().to_string_lossy().replace('\\', "/");
    assert!(!rel1.contains("agents/rel_span_run"), "relative path leaked registered span: {rel1}");
    assert!(rel1.starts_with("agents/run-"), "expected run-<hex16> fallback: {rel1}");
    assert_eq!(prep1.path.parent(), prep2.path.parent(), "siblings must share hashed run dir");

    // 2. Secret matching basename prefix "001-" hashes basename instead of leaking it.
    let p_base = make_proj(&["001-"]);
    let prep_base =
        Transcript::prepare(root, "parent-1", dir.path(), &json!({ "run_id": "r_ok", "seq": 1 }), None, Some(&p_base))
            .unwrap();
    let rel_base = prep_base.path.strip_prefix(dir.path()).unwrap().to_string_lossy().replace('\\', "/");
    assert!(!rel_base.contains("001-"), "basename leaked registered prefix: {rel_base}");

    // 3. Exhausting dir_run fallbacks fails closed before create_new.
    let p_triple = make_proj(&["agents/r_triple", "agents/run-", "agents/r-"]);
    let err = Transcript::prepare(
        root,
        "parent-1",
        dir.path(),
        &json!({ "run_id": "r_triple", "seq": 2 }),
        None,
        Some(&p_triple),
    )
    .err()
    .expect("exhausted fallbacks must fail closed")
    .to_string();
    assert!(err.contains("PROJECTION_INVALID"), "unexpected error: {err}");
    assert!(!dir.path().join("agents/r_triple").exists());

    // 4. Registering "agents/" fails closed without creating anything on disk.
    let p_prefix = make_proj(&["agents/"]);
    let err_prefix = Transcript::prepare(
        root,
        "parent-1",
        dir.path(),
        &json!({ "run_id": "blocked", "seq": 3 }),
        None,
        Some(&p_prefix),
    )
    .err()
    .expect("unresolvable agents/ overlap must fail closed")
    .to_string();
    assert!(err_prefix.contains("PROJECTION_INVALID"), "unexpected error: {err_prefix}");
    assert!(!dir.path().join("agents/blocked").exists());
}

#[test]
fn finish_create_cleans_up_rejected_oversized_header_and_preserves_replaced_path() {
    let dir = TempDir::new("mare-child-transcript-cleanup-test");
    let root = dir.path().to_str().unwrap();

    // 1. Oversized (>bounded::MAX_BYTES) header is rejected before writing; held-handle cleanup
    //    removes the empty transcript, lock/commit sidecars, and empty run dir without leaving orphans.
    let limit = mare_store::bounded::MAX_BYTES as usize;
    let oversized_spec = json!({
        "run_id": "run_big_hdr",
        "seq": 1,
        "description": "x".repeat(limit + 1024),
    });
    let prep_big = Transcript::prepare(root, "parent-1", dir.path(), &oversized_spec, None, None).unwrap();
    let big_path = prep_big.path.clone();
    let err_big = Transcript::finish_create(prep_big).err().expect("oversized header must fail");
    assert!(err_big.contains(&limit.to_string()) || err_big.contains("session.invalid_record"), "{err_big}");
    assert!(!big_path.exists(), "empty rejected transcript must not remain on disk");
    assert!(!mare_store::lock_path(&big_path).exists(), "lock sidecar must be removed");
    assert!(!mare_store::commit_path(&big_path).exists(), "commit sidecar must be removed");
    assert!(!big_path.parent().unwrap().exists(), "empty run dir must be removed");

    // 2. If another file replaces `path` before append_batch runs, finish_create must NOT fall
    //    back to pathname deletion and must preserve the replacement file untouched.
    let prep_rep =
        Transcript::prepare(root, "parent-1", dir.path(), &json!({ "run_id": "run_rep", "seq": 1 }), None, None)
            .unwrap();
    let rep_path = prep_rep.path.clone();
    AFTER_FINISH_CREATE_OPEN.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(|p| {
            std::fs::remove_file(p).unwrap();
            std::fs::write(p, "{\"type\":\"session\",\"version\":3,\"session_id\":\"replacement-id\"}\n").unwrap();
        }));
    });
    let err_rep = Transcript::finish_create(prep_rep).err().expect("replaced file must fail create");
    assert!(err_rep.contains("identity changed"), "unexpected error: {err_rep}");
    assert_eq!(
        std::fs::read_to_string(&rep_path).unwrap(),
        "{\"type\":\"session\",\"version\":3,\"session_id\":\"replacement-id\"}\n",
        "replacement file on disk must remain completely intact"
    );
}

#[tokio::test]
async fn reopen_preserves_messages_and_parent_chain_and_rejects_unclean_or_mismatched() {
    let dir = TempDir::new("mare-child-transcript-reopen-test");
    let root = dir.path().to_str().unwrap();
    let spec = json!({ "type": "general", "task": "initial", "run_id": "run_reopen", "seq": 1 });
    let prep = Transcript::prepare(root, "parent-A", dir.path(), &spec, None, None).unwrap();
    let child_id = prep.id.clone();
    let t1 = Transcript::finish_create(prep).unwrap();
    let path = t1.path().to_path_buf();

    let e1 = t1.append(json!({ "role": "user", "content": [{ "type": "text", "text": "turn1" }] }), None).unwrap();
    let e2 = t1
        .append(
            json!({
                "role": "assistant",
                "provider_id": "spy",
                "model_id": "echo",
                "content": [{ "type": "text", "text": "reply1" }]
            }),
            None,
        )
        .unwrap();

    // Still-running transcript (lock held or unclosed `state: "running"` on disk) must be rejected.
    let running_err = Transcript::reopen_async(path.clone(), child_id.clone(), Some("parent-A".into()))
        .await
        .err()
        .expect("live open transcript must fail reopen");
    assert!(matches!(running_err, ReopenTranscriptError::Rejected(_) | ReopenTranscriptError::Io(_)));

    // Even after lock release without a clean close, a transcript ending in `state: "running"`
    // must be rejected as `Rejected`.
    let prep_unclosed = Transcript::prepare(root, "parent-A", dir.path(), &spec, None, None).unwrap();
    let unclosed_id = prep_unclosed.id.clone();
    let t_unclosed = Transcript::finish_create(prep_unclosed).unwrap();
    let unclosed_path = t_unclosed.path().to_path_buf();
    drop(t_unclosed);
    assert!(matches!(
        Transcript::reopen_async(unclosed_path, unclosed_id, Some("parent-A".into())).await.err(),
        Some(ReopenTranscriptError::Rejected(_))
    ));

    // Close cleanly and reopen.
    t1.close(true).unwrap();

    // Wrong session_id or wrong parent_session_id must be rejected as Mismatch.
    assert!(matches!(
        Transcript::reopen_async(path.clone(), "wrong-id".into(), Some("parent-A".into())).await.err(),
        Some(ReopenTranscriptError::Mismatch(_))
    ));
    assert!(matches!(
        Transcript::reopen_async(path.clone(), child_id.clone(), Some("parent-B".into())).await.err(),
        Some(ReopenTranscriptError::Mismatch(_))
    ));

    let reopened = Transcript::reopen_async(path.clone(), child_id.clone(), Some("parent-A".into()))
        .await
        .expect("cleanly closed transcript should reopen");
    assert_eq!(reopened.messages.len(), 2);
    assert_eq!(reopened.last_model.as_deref(), Some("spy/echo"));
    assert_eq!(reopened.agent_type.as_deref(), Some("general"));
    let e3 = reopened
        .transcript
        .append_async(json!({ "role": "user", "content": [{ "type": "text", "text": "turn2" }] }), None)
        .await
        .unwrap();
    reopened.transcript.close_async(true).await.unwrap();

    // Verify `e3` chained its `parent_entry_id` directly to `e2`.
    let mut f = mare_store::SessionFile::open_existing(&path, None).unwrap();
    let entries = f.read_snapshot(None).unwrap();
    let m3 = entries.iter().find(|e| e["entry_id"] == e3).expect("turn2 message entry");
    assert_eq!(m3["parent_entry_id"].as_str(), Some(e2.as_str()));
    assert_ne!(e1, e3);
    let last_state = entries.iter().rfind(|e| e["type"] == "state").unwrap();
    assert_eq!(last_state["state"], "closed");
    assert_eq!(last_state["ok"], true);

    // Failed (`ok = false`) transcript must also be rejected on reopen.
    let prep_fail = Transcript::prepare(root, "parent-A", dir.path(), &spec, None, None).unwrap();
    let fail_id = prep_fail.id.clone();
    let t_fail = Transcript::finish_create(prep_fail).unwrap();
    let fail_path = t_fail.path().to_path_buf();
    t_fail.close(false).unwrap();
    assert!(matches!(
        Transcript::reopen_async(fail_path, fail_id, Some("parent-A".into())).await.err(),
        Some(ReopenTranscriptError::Rejected(_))
    ));
}
