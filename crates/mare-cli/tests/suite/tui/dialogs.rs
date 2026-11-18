//! Approval dialogs, exit confirmation, notification cards and Lua-driven selects.

use super::*;

/// The approval dialog (read-only preset, a write needs approval): allowing runs the tool,
/// denying tells the model.
#[tokio::test]
async fn the_approval_dialog_allows_and_denies() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "A" } }] },
            { "text": "wrote a" },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "b.txt", "content": "B" } }] },
            { "text": "done b" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut t = Term::with(script, cfg, 80, 24).await;
        let cwd = t._env.cwd.clone();
        t.submit("write a").await;
        // the dialog and the running turn (spinner, queue placeholder) are separate events
        t.until("the approval dialog over the running turn", |s| {
            s.contains("Allow once") && s.contains("esc to interrupt")
        })
        .await;
        insta::assert_snapshot!("approval_dialog", t.snap().await);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert_eq!(
            std::fs::read_to_string(cwd.join("a.txt")).ok().as_deref(),
            Some("A"),
            "the allowed write didn't land in {}; screen:\n{}",
            cwd.display(),
            t.screen()
        );
        t.submit("write b").await;
        t.until("the second dialog", |s| s.contains("Allow once")).await;
        // `n` denies and asks why; the answer reaches the model in the tool result
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("the reason prompt", |s| s.contains("Tell the model why")).await;
        t.vt.type_str("use the scratch dir");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert!(!cwd.join("b.txt").exists(), "denied write must not run");
        global(&t.vt.host, "AG", t.vt.host.service_table("agent").unwrap());
        let messages: String = eval(&t.vt.host, "return mare.json.encode(AG:messages(nil))").await;
        assert!(messages.contains("denied by the user: use the scratch dir. Do not retry"), "{messages}");
    })
    .await
}

#[path = "dialogs/approvals_and_select.rs"]
mod approvals_and_select;
#[path = "dialogs/questions_and_child.rs"]
mod questions_and_child;
