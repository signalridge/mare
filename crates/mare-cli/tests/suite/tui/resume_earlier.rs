//! #1174: a resumed transcript replays only its last page of messages; `/earlier` draws the
//! older ones (dim `crates/dim-cli/src/ui/commands.rs:187` `/earlier` "load earlier
//! conversation", `crates/dim-cli/src/ui/tui.rs:9930` `reveal_earlier` rebuilding the window
//! one page further back; Codex `codex-rs/tui/src/app/history_pagination.rs:26`
//! `request_older_history_page`).

use super::*;

#[tokio::test]
async fn earlier_shows_messages_before_the_resumed_window() {
    local(async {
        let mut entries = Vec::new();
        let mut parent: Option<String> = None;
        for i in 1..=20 {
            for (role, text) in [("user", format!("PROMPT{i:02}")), ("assistant", format!("REPLY{i:02}"))] {
                let id = format!("{role}-{i}");
                entries.push(msg(&id, parent.as_deref(), role, &text));
                parent = Some(id);
            }
        }
        let path = std::cell::RefCell::new(None);
        let mut t = Term::build(json!([]), json!({}), json!({}), 90, 40, |env| {
            *path.borrow_mut() = Some(env.write_session("2026-01-01T00-00-00_long.jsonl", &entries));
        })
        .await;
        let path = path.into_inner().unwrap();
        global(&t.vt.host, "S", t.vt.host.service_table("session").unwrap());
        exec(&t.vt.host, &format!("S:load({{ path = {:?} }})", path.to_string_lossy())).await;
        t.until("resumed", |s| s.contains("REPLY20")).await;
        let hist = t.history();
        assert!(hist.contains("10 earlier messages (/earlier"), "the hidden count and how to show them:\n{hist}");
        assert!(!hist.contains("PROMPT01"), "the first page is not replayed on resume:\n{hist}");

        t.submit("/earlier").await;
        t.until_vt("the earlier messages", |t| t.history().contains("PROMPT01")).await;
        let hist = t.history();
        let (first, last) = (hist.rfind("PROMPT01").unwrap(), hist.rfind("REPLY20").unwrap());
        assert!(first < last, "earlier messages come before the later ones:\n{hist}");
    })
    .await
}
