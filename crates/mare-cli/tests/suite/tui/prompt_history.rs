//! Prompt history persistence: `prompt_history = "memory"` and `--no-session` keep Up / Ctrl+R
//! for the run without writing `history.jsonl` (nor, under `--no-session`, `lua-history`).

use super::*;

/// Up recalls `newest`, and Ctrl+R (from browsing) lists it above `older`; Enter takes the pick
/// and the input is emptied again.
async fn recall(t: &mut Term, newest: &str, older: &str) {
    t.key(KeyCode::Up, Modifiers::NONE);
    t.step().await;
    assert_eq!(t.vt.editor_text(), newest);
    t.ctrl('r');
    t.until("the history search lists both entries", |s| {
        s.contains("Search history") && s.find(newest).zip(s.rfind(older)).is_some_and(|(n, o)| n < o)
    })
    .await;
    t.key(KeyCode::Enter, Modifiers::NONE);
    t.until("the history search closed", |s| !s.contains("Search history")).await;
    t.key(KeyCode::End, Modifiers::NONE);
    t.ctrl('u');
    t.step().await;
    assert_eq!(t.vt.editor_text(), "");
}

/// `"memory"`: this run's prompts are recalled, the file is left as it was, and the entries
/// already in it still page in (writing is gated, reading is not).
#[tokio::test]
async fn memory_prompt_history_recalls_this_run_and_old_entries_but_writes_nothing() {
    local(async {
        let seeded = "\"seeded entry\"\n";
        let mut t =
            Term::build(json!([{ "text": "ok" }]), json!({ "prompt_history": "memory" }), json!({}), 80, 24, |env| {
                let state = env.home.path().join("state");
                std::fs::create_dir_all(&state).unwrap();
                std::fs::write(state.join("history.jsonl"), seeded).unwrap();
            })
            .await;
        t.submit("secret paste").await;
        t.idle().await;
        recall(&mut t, "secret paste", "seeded entry").await;

        let path = t._env.home.path().join("state/history.jsonl");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), seeded, "memory mode must not append");
    })
    .await
}

/// `--no-session`: neither a submitted prompt nor a draft cleared with Ctrl+C reaches
/// `history.jsonl`, and `/lua` input does not reach `lua-history`; Up still recalls both.
#[tokio::test]
async fn no_session_writes_neither_prompt_history_nor_lua_history() {
    local(async {
        let mut t =
            Term::build(json!([{ "text": "ok" }]), json!({}), json!({ "no_session": true }), 80, 24, |_| {}).await;
        t.submit("secret paste").await;
        t.idle().await;
        t.vt.type_str("secret draft");
        t.ctrl('c');
        t.step().await;
        assert_eq!(t.vt.editor_text(), "", "Ctrl+C clears the draft");
        recall(&mut t, "secret draft", "secret paste").await;

        t.submit("/lua 6 * 7").await;
        t.until_vt("the Lua result", |t| t.history().lines().any(|line| line.trim() == "42")).await;

        let state = t._env.home.path().join("state");
        assert!(!state.join("history.jsonl").exists(), "--no-session must not write history.jsonl");
        assert!(!state.join("lua-history").exists(), "--no-session must not write lua-history");
    })
    .await
}
