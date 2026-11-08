//! Resume correctness: a compaction on another branch must not cut the current branch's
//! ancestry (small files exercise the reverse reader's partial flag too), and an interrupted
//! turn can be continued without a new prompt.

use std::path::Path;

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;
use serde_json::json;

fn write_session(home: &Path, cwd: &Path, entries: &[serde_json::Value]) {
    let slug = format!(
        "--{}--",
        cwd.to_string_lossy()
            .trim_start_matches('/')
            .chars()
            .map(|c| if c.is_alphanumeric() || c == '.' || c == '_' { c } else { '-' })
            .collect::<String>()
    );
    let dir = home.join("state/sessions").join(slug);
    std::fs::create_dir_all(&dir).unwrap();
    let mut out = String::new();
    out.push_str(&json!({"type": "session", "version": 2, "id": "s1", "cwd": cwd}).to_string());
    out.push('\n');
    for e in entries {
        out.push_str(&e.to_string());
        out.push('\n');
    }
    std::fs::write(dir.join("2026-01-01T00-00-00_test.jsonl"), out).unwrap();
}

fn msg(id: &str, parent: Option<&str>, role: &str, text: &str) -> serde_json::Value {
    json!({"type": "message", "id": id, "parent": parent,
           "message": {"role": role, "content": [{"type": "text", "text": text}]}})
}

async fn resume(home: &Path, cwd: &Path) -> std::sync::Arc<Host> {
    unsafe { std::env::set_var("MARE_HOME", home) };
    Host::new(HostOptions {
        cwd: cwd.to_path_buf(),
        mode: Mode::Print,
        config: json!({ "model": "faux/echo" }),
        load_init: false,
        project_trusted: false,
        args: json!({ "continue": true }),
        no_user_plugins: true,
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn resume_fixes() {
    tokio::task::LocalSet::new().run_until(inner()).await
}

async fn inner() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(work.path()).unwrap();

    // branch A: u1 a1 u2 a2 + compaction C (keeps u2); then back to a1 and a new branch u3 a3
    write_session(
        home.path(),
        &cwd,
        &[
            msg("u1", None, "user", "original task"),
            msg("a1", Some("u1"), "assistant", "ack"),
            msg("u2", Some("a1"), "user", "branch A"),
            msg("a2", Some("u2"), "assistant", "on A"),
            json!({"type": "compaction", "id": "c1", "parent": "a2", "summary": "A summary", "first_kept": "u2"}),
            json!({"type": "leaf", "target": "a1"}),
            msg("u3", Some("a1"), "user", "branch B"),
            msg("a3", Some("u3"), "assistant", "on B"),
        ],
    );
    let h = resume(home.path(), &cwd).await;
    let msgs = h.state().await;
    assert_eq!(msgs["message_count"], 4, "current branch must keep its ancestors (u1 a1 u3 a3): {msgs}");
    h.shutdown().await;

    // an interrupted turn (last message is a user message) continues without a new prompt
    let home2 = tempfile::tempdir().unwrap();
    write_session(home2.path(), &cwd, &[msg("u1", None, "user", "do the thing")]);
    let h = resume(home2.path(), &cwd).await;
    assert_eq!(h.state().await["message_count"], 1);
    let res = h.continue_turn().await.unwrap();
    assert!(res["error"].is_null(), "{res}");
    assert_eq!(h.state().await["message_count"], 2, "continue adds the answer, no new user message");
    let again = h.continue_turn().await.unwrap();
    assert_eq!(again["error"], "nothing to continue");
    h.shutdown().await;
}
