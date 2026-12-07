use super::*;

#[test]
fn a_cancelled_append_rollback_is_rebuilt_before_the_retry_is_indexed() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/session.jsonl");
    append(&path, &[header("session", "/w"), user("1", "first", 1)]);
    let original = std::fs::read(&path).unwrap();
    let s = ready(&root).unwrap();
    s.lock().unwrap().set_checkpoint(&path, &checkpoint(&path)).unwrap();

    append(&path, &[user("2", "cancelled", 2)]);
    s.lock().unwrap().update(&path, None).unwrap();
    assert_eq!(all(&s.lock().unwrap())[0].message_count, 2);

    // Model the writer truncating an uncommitted/cancelled append back to its previous boundary.
    std::fs::write(&path, original).unwrap();
    s.lock().unwrap().update(&path, None).unwrap();
    let ix = s.lock().unwrap();
    let row = all(&ix).remove(0);
    assert_eq!(row.message_count, 1);
    assert_eq!(row.last_input.as_deref(), Some("first"));
    assert_eq!(ix.checkpoint(&path).unwrap(), None, "rollback invalidates the append-era checkpoint");
    drop(ix);

    append(&path, &[user("2", "retried", 3)]);
    s.lock().unwrap().update(&path, None).unwrap();
    let rows = all(&s.lock().unwrap());
    assert_eq!(rows[0].message_count, 2, "the retried record is counted once");
    assert_eq!(rows[0].last_input.as_deref(), Some("retried"));
}

#[test]
fn reconcile_removes_a_first_batch_rolled_back_to_an_empty_file() {
    let dir = OwnedTempDir::new();
    let root = dir.path().join("sessions");
    let path = root.join("--w--/new.jsonl");
    let mut writer = crate::SessionFile::open(&path).unwrap();
    let s = ready(&root).unwrap();
    let source_for_index = path.clone();
    let index_for_hook = s.clone();
    crate::session_file::BEFORE_ROLLBACK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            index_for_hook.lock().unwrap().update(&source_for_index, None).unwrap();
        }));
    });
    crate::session_file::FAIL_NEXT_SYNC.with(|fail| fail.set(true));
    assert!(writer.append_batch(&[header("new-session", "/w"), user("1", "cancelled", 1)], true).is_err());
    assert_eq!(ids(&all(&s.lock().unwrap())), ["new-session"], "the racing catch-up saw the batch before rollback");

    let reconciled = reconcile(&s).unwrap();
    assert_eq!((reconciled.updated, reconciled.removed), (0, 1));
    assert_eq!(s.lock().unwrap().count().unwrap(), 0);

    writer.append_batch(&[header("new-session", "/w"), user("1", "retried", 2)], true).unwrap();
    let reconciled = reconcile(&s).unwrap();
    assert_eq!(reconciled.updated, 1);
    let rows = all(&s.lock().unwrap());
    assert_eq!(ids(&rows), ["new-session"]);
    assert_eq!(rows[0].last_input.as_deref(), Some("retried"));
}
