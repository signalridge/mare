use super::*;
use mare_shared::ui::{Mode, SelectItem};
use std::{
    cell::RefCell,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
};

/// Output a test can read while `drive` is still writing it.
#[derive(Clone, Default)]
struct LiveOut(Rc<RefCell<Vec<u8>>>);

impl LiveOut {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.borrow()).into_owned()
    }
}

impl std::io::Write for LiveOut {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn plain_multi_select_returns_all_chosen_indices() {
    let ui = UiShared::new();
    let mut out = Vec::new();
    let mut p = Plain {
        out: &mut out,
        ui,
        blocks: HashMap::new(),
        pending: None,
        working: None,
        pending_prompt: None,
        quit: false,
    };
    let (tx, rx) = oneshot::channel();
    p.handle(UiCmd::Select {
        title: "Choose".into(),
        title_right: vec![],
        split: Default::default(),
        items: vec![
            SelectItem { label: "one".into(), ..Default::default() },
            SelectItem { label: "heading".into(), header: true, ..Default::default() },
            SelectItem { label: "two".into(), ..Default::default() },
        ],
        selected: 0,
        multi: true,
        accept_label: None,
        allow_search: true,
        filter: String::new(),
        tabs: vec![],
        tab: 0,
        kind: "list".into(),
        keys: vec![],
        body: vec![],
        vim: false,
        highlight: None,
        reply: tx,
        token: 0,
        modal_id: 0,
        approval: false,
        approval_subagent_id: None,
        background: false,
        preserve_selection: false,
    });
    assert!(p.answer("1,2"));
    let answer = rx.await.unwrap().unwrap();
    assert_eq!(answer.selected_indices, [0, 2]);
}

#[tokio::test]
async fn plain_select_preserves_original_item_id_when_select_update_is_ignored() {
    let ui = UiShared::new();
    let mut out = Vec::new();
    let mut p = Plain {
        out: &mut out,
        ui,
        blocks: HashMap::new(),
        pending: None,
        working: None,
        pending_prompt: None,
        quit: false,
    };
    let (tx, rx) = oneshot::channel();
    p.handle(UiCmd::Select {
        title: "Select model".into(),
        title_right: vec![],
        split: Default::default(),
        items: vec![
            SelectItem {
                label: "deepseek/deepseek-chat".into(),
                item_id: Some("deepseek/deepseek-chat".into()),
                ..Default::default()
            },
            SelectItem {
                label: "openai/gpt-6.1-terra".into(),
                item_id: Some("openai/gpt-6.1-terra".into()),
                ..Default::default()
            },
        ],
        selected: 0,
        multi: false,
        accept_label: None,
        allow_search: true,
        filter: String::new(),
        tabs: vec![],
        tab: 0,
        kind: "list".into(),
        keys: vec![],
        body: vec![],
        vim: false,
        highlight: None,
        reply: tx,
        token: 1,
        modal_id: 1,
        approval: false,
        approval_subagent_id: None,
        background: false,
        preserve_selection: false,
    });
    // Plain mode ignores SelectUpdate; typing "1" must still carry the original item's item_id.
    p.handle(UiCmd::SelectUpdate {
        token: 1,
        items: vec![SelectItem {
            label: "deepseek/deepseek-000-new".into(),
            item_id: Some("deepseek/deepseek-000-new".into()),
            ..Default::default()
        }],
        tabs: vec![],
    });
    assert!(p.answer("1"));
    let answer = rx.await.unwrap().unwrap();
    assert_eq!(answer.index, 0);
    assert_eq!(answer.item_id.as_deref(), Some("deepseek/deepseek-chat"));
}

struct EofInput(Option<oneshot::Sender<()>>);

impl tokio::io::AsyncRead for EofInput {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncBufRead for EofInput {
    fn poll_fill_buf(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<&[u8]>> {
        if let Some(tx) = self.0.take() {
            tx.send(()).unwrap();
        }
        Poll::Ready(Ok(&[]))
    }

    fn consume(self: Pin<&mut Self>, _: usize) {}
}

#[tokio::test(flavor = "current_thread")]
async fn eof_cancels_pending_and_queued_questions_without_losing_replies() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let ui = UiShared::new();
            let (tx, rx) = mpsc::unbounded_channel();
            *ui.tx.write().unwrap() = Some(tx.clone());
            let opts = HostOptions {
                cwd: dir.path().to_path_buf(),
                mode: Mode::Tui,
                config: serde_json::json!({
                    "plugins": {
                        "onboarding": { "enabled": false, "plugins": false }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: serde_json::json!({}),
                no_user_plugins: true,
            };
            let host = Host::with_ui(opts, ui.clone()).await.unwrap();
            let (input_tx, input_rx) = oneshot::channel();
            tx.send(UiCmd::Input {
                title: "input".into(),
                placeholder: "".into(),
                default: "".into(),
                secret: false,
                reply: input_tx,
                modal_id: 0,
                approval_subagent_id: None,
                background: false,
            })
            .unwrap();
            let (select_tx, select_rx) = oneshot::channel();
            let delayed_tx = tx.clone();
            let (eof_tx, eof_rx) = oneshot::channel();
            // EOF notification happens while drive polls next_line. On this LocalSet,
            // the sender task cannot run until drive finishes its synchronous EOF
            // branch (including cancel_pending) and yields at the next select.
            let late_question = tokio::task::spawn_local(async move {
                eof_rx.await.unwrap();
                let (late_tx, late_rx) = oneshot::channel();
                delayed_tx
                    .send(UiCmd::Input {
                        title: "late input".into(),
                        placeholder: "".into(),
                        default: "".into(),
                        secret: false,
                        reply: late_tx,
                        modal_id: 0,
                        approval_subagent_id: None,
                        background: false,
                    })
                    .unwrap();
                assert_eq!(
                    tokio::time::timeout(std::time::Duration::from_secs(2), late_rx)
                        .await
                        .expect("a question arriving after EOF must cancel immediately")
                        .unwrap(),
                    Err(Dismissed::Cancelled),
                    "a question arriving after EOF must cancel"
                );
            });
            tx.send(UiCmd::Select {
                title: "select".into(),
                title_right: vec![],
                split: Default::default(),
                items: vec![],
                selected: 0,
                multi: false,
                accept_label: None,
                allow_search: true,
                filter: String::new(),
                tabs: vec![],
                tab: 0,
                kind: "list".into(),
                keys: vec![],
                body: vec![],
                vim: false,
                highlight: None,
                reply: select_tx,
                token: 0,
                modal_id: 0,
                approval: false,
                approval_subagent_id: None,
                background: false,
                preserve_selection: false,
            })
            .unwrap();
            let mut out = Vec::new();
            let finished = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                drive(host.clone(), ui, rx, EofInput(Some(eof_tx)), &mut out, None, false),
            )
            .await;
            assert_eq!(input_rx.await.unwrap(), Err(Dismissed::Cancelled), "EOF is not the input string q");
            finished.expect("plain frontend stalled after EOF");
            assert!(
                matches!(select_rx.await.unwrap(), Err(Dismissed::Cancelled)),
                "a queued question must not replace the pending one"
            );
            late_question.await.expect("late question task failed");
            host.shutdown().await;
        })
        .await;
}

#[test]
fn plain_cancel_modal_clears_pending_and_input_default_works() {
    let ui = UiShared::new();
    let mut out = Vec::new();
    let mut p = Plain {
        out: &mut out,
        ui,
        blocks: HashMap::new(),
        pending: None,
        working: None,
        pending_prompt: None,
        quit: false,
    };

    // 1. Input with modal_id=42 is cancelled by CancelModal { modal_id: 42 }, freeing pending slot
    let (tx1, _rx1) = oneshot::channel();
    p.handle(UiCmd::Input {
        title: "First".into(),
        placeholder: "".into(),
        default: "".into(),
        secret: false,
        reply: tx1,
        modal_id: 42,
        approval_subagent_id: None,
        background: false,
    });
    assert!(p.pending.is_some());
    p.handle(UiCmd::CancelModal { modal_id: 99 }); // non-matching id leaves it open
    assert!(p.pending.is_some());
    p.handle(UiCmd::CancelModal { modal_id: 42 });
    assert!(p.pending.is_none());

    // 2. Subsequent Input with default returns default on empty line
    let (tx2, mut rx2) = oneshot::channel();
    p.handle(UiCmd::Input {
        title: "Second".into(),
        placeholder: "".into(),
        default: "prefilled".into(),
        secret: false,
        reply: tx2,
        modal_id: 43,
        approval_subagent_id: None,
        background: false,
    });
    assert!(p.answer(""));
    assert_eq!(rx2.try_recv().unwrap(), Ok("prefilled".to_string()));
    assert!(String::from_utf8_lossy(&out).contains("[default: prefilled]"));
}

#[tokio::test(flavor = "current_thread")]
async fn plain_drive_restores_startup_gc_threshold() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let ui = UiShared::new();
            let (tx, rx) = mpsc::unbounded_channel();
            *ui.tx.write().unwrap() = Some(tx);
            let opts = HostOptions {
                cwd: dir.path().to_path_buf(),
                mode: Mode::Tui,
                config: serde_json::json!({
                    "plugins": {
                        "onboarding": { "enabled": false, "plugins": false }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: serde_json::json!({}),
                no_user_plugins: true,
            };
            let host = Host::with_ui(opts, ui.clone()).await.unwrap();
            let gc_param =
                |h: &Host| -> i32 { h.lua().load(r#"return collectgarbage("param", "minormajor")"#).eval().unwrap() };
            assert_eq!(gc_param(&host), 1000, "Mode::Tui startup must begin with raised GC threshold");
            let mut out = Vec::new();
            let _ = drive(host.clone(), ui, rx, tokio::io::empty(), &mut out, None, false).await;
            assert_eq!(gc_param(&host), 68, "plain mode must restore default generational GC threshold");
            host.shutdown().await;
        })
        .await;
}

#[test]
fn plain_sanitizes_ansi_and_hides_secret_input_default() {
    let ui = UiShared::new();
    let mut out = Vec::new();
    let mut p = Plain {
        out: &mut out,
        ui,
        blocks: HashMap::new(),
        pending: None,
        working: None,
        pending_prompt: None,
        quit: false,
    };
    p.handle(UiCmd::Notify {
        text: "alert\x1b]52;c;pwnd\x07\x1b[31m text".into(),
        level: "warn\x1b[2J".into(),
        id: None,
    });
    let (tx_conf, _rx_conf) = oneshot::channel();
    p.handle(UiCmd::Select {
        title: "Confirm\x1b[31m?".into(),
        title_right: vec![],
        split: Default::default(),
        items: vec![
            SelectItem { label: "Yes\x1b[32m".into(), ..Default::default() },
            SelectItem { label: "No\x1b[31m".into(), ..Default::default() },
        ],
        selected: 0,
        multi: false,
        accept_label: None,
        allow_search: false,
        filter: String::new(),
        tabs: vec![],
        tab: 0,
        kind: "confirm".into(),
        keys: vec![],
        body: vec!["line\x1b[2J".into()],
        vim: false,
        highlight: None,
        reply: tx_conf,
        token: 0,
        modal_id: 0,
        approval: false,
        approval_subagent_id: None,
        background: false,
        preserve_selection: false,
    });
    p.answer("n");

    let (tx_sec, mut rx_sec) = oneshot::channel();
    p.handle(UiCmd::Input {
        title: "Token\x1b[33m".into(),
        placeholder: "".into(),
        default: "sk-secret-default\x1b[31m".into(),
        secret: true,
        reply: tx_sec,
        modal_id: 0,
        approval_subagent_id: None,
        background: false,
    });
    assert!(p.answer(""));
    assert_eq!(rx_sec.try_recv().unwrap(), Ok("sk-secret-default\x1b[31m".to_string()));

    let rendered = String::from_utf8(out).unwrap();
    assert!(!rendered.contains('\x1b') && !rendered.contains('\x07'), "plain leaked escape chars: {rendered:?}");
    assert!(rendered.contains("Token> "), "{rendered}");
    assert!(!rendered.contains("sk-secret-default"), "secret default must never be printed: {rendered}");
}

#[tokio::test(flavor = "current_thread")]
async fn plain_prompt_waits_for_turn_end_summary_and_dedups_chooser_preview() {
    use mare_shared::ui::{BlockPatch, Node};
    let ui = UiShared::new();
    let (tx, rx) = mpsc::unbounded_channel();
    let mut out = Vec::new();
    let mut p = Plain {
        out: &mut out,
        ui: ui.clone(),
        blocks: HashMap::new(),
        pending: None,
        working: None,
        pending_prompt: None,
        quit: false,
    };
    let (sel_tx, _sel_rx) = oneshot::channel();
    p.handle(UiCmd::Select {
        title: "Plugins".into(),
        title_right: vec![],
        split: Default::default(),
        items: vec![SelectItem {
            label: "mermaid".into(),
            detail: Some("Render diagrams · installs mmdc".into()),
            preview: Some(Node::Lines(vec![
                Node::Line(Line::raw("mermaid")),
                Node::Line(Line::raw("Render diagrams")),
                Node::Line(Line::raw("Source: official")),
            ])),
            ..Default::default()
        }],
        selected: 0,
        multi: true,
        accept_label: None,
        allow_search: true,
        filter: String::new(),
        tabs: vec![],
        tab: 0,
        kind: "list".into(),
        keys: vec![],
        body: vec![],
        vim: false,
        highlight: None,
        reply: sel_tx,
        token: 0,
        modal_id: 0,
        approval: false,
        approval_subagent_id: None,
        background: false,
        preserve_selection: false,
    });
    let select_text = String::from_utf8(out).unwrap();
    assert_eq!(select_text.matches("Render diagrams").count(), 1, "preview duplicated detail:\n{select_text}");
    assert!(select_text.contains("Source: official"), "non-duplicate preview metadata kept:\n{select_text}");

    // Verify `drive` prints `worked 3s · 5 tokens` BEFORE `> ` even when `Working(None)`
    // arrives just ahead of the `turn_end` block.
    tokio::task::LocalSet::new()
        .run_until(async move {
            let dir = tempfile::tempdir().unwrap();
            *ui.tx.write().unwrap() = Some(tx.clone());
            let opts = HostOptions {
                cwd: dir.path().to_path_buf(),
                mode: Mode::Tui,
                config: serde_json::json!({
                    "plugins": {
                        "onboarding": { "enabled": false, "plugins": false }
                    }
                }),
                load_init: false,
                project_trusted: false,
                args: serde_json::json!({}),
                no_user_plugins: true,
            };
            let host = Host::with_ui(opts, ui.clone()).await.unwrap();
            let (in_tx, in_rx) = tokio::io::duplex(64);
            let mut out = LiveOut::default();
            let seen = out.clone();
            tokio::task::spawn_local(async move {
                let _ = tx.send(UiCmd::Working { label: Some("Thinking".into()), detail: None, background: false });
                tokio::task::yield_now().await;
                let _ = tx.send(UiCmd::Working { label: None, detail: None, background: false });
                tokio::task::yield_now().await;
                let _ = tx.send(UiCmd::BlockPush {
                    id: 99,
                    kind: "info".into(),
                    patch: BlockPatch {
                        node: Some(Node::Line(Line::raw("worked 3s · 5 tokens · 00:42"))),
                        ..Default::default()
                    },
                });
                let _ = tx.send(UiCmd::BlockFinish { id: 99 });
                // No prompt is printed once the input has ended, so keep it open until the prompt is there.
                let prompted = || seen.text().split_once("worked 3s").is_some_and(|(_, rest)| rest.contains("\n> "));
                let _ = tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    while !prompted() {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                })
                .await;
                drop(in_tx);
            });
            let _ = drive(host.clone(), ui, rx, tokio::io::BufReader::new(in_rx), &mut out, None, true).await;
            let text = out.text();
            let summary_pos = text.find("worked 3s · 5 tokens · 00:42").expect("summary printed");
            let after_summary = &text[summary_pos..];
            assert!(after_summary.contains("\n> "), "prompt must follow summary:\n{text}");
            assert!(!text.contains("> worked 3s"), "prompt must never precede summary:\n{text}");
            host.shutdown().await;
        })
        .await;
}

struct ScopedHome(Option<std::ffi::OsString>);
impl ScopedHome {
    fn set(path: &std::path::Path) -> Self {
        let prev = std::env::var_os("MARE_HOME");
        // SAFETY: callers hold `crate::HOST_TEST_LOCK`.
        unsafe { std::env::set_var("MARE_HOME", path) };
        Self(prev)
    }
}
impl Drop for ScopedHome {
    fn drop(&mut self) {
        // SAFETY: paired with `ScopedHome::set` under `crate::HOST_TEST_LOCK`.
        match self.0.take() {
            Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
            None => unsafe { std::env::remove_var("MARE_HOME") },
        }
    }
}

/// Regression for #1033: plain mode must wait for `app/ready` (including `--resume` picker)
/// before dispatching the initial CLI prompt, and skip it when `resume_error` is set.
#[tokio::test(flavor = "current_thread")]
async fn plain_initial_prompt_waits_for_app_ready_resume_picker_and_skips_on_resume_error() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _lock = crate::HOST_TEST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home = ScopedHome::set(home.path());
            let work = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(home.path().join("config")).unwrap();
            std::fs::write(
                home.path().join("config/init.lua"),
                "mare.setup { model = 'faux/echo', plugins = { permissions = { enabled = false }, onboarding = { enabled = false, plugins = false } } }\n",
            )
            .unwrap();

            // 1. Seed a real saved session on disk for `work`.
            let saved_id = "saved-resume-s1".to_string();
            let sess_dir = home.path().join("state/sessions").join(mare_store::cwd_slug(work.path()));
            std::fs::create_dir_all(&sess_dir).unwrap();
            let header = serde_json::json!({
                "type": "session",
                "version": mare_store::CURRENT_VERSION,
                "session_id": saved_id,
                "cwd": work.path()
            });
            let msg = serde_json::json!({
                "type": "message",
                "entry_id": "old-1",
                "parent_entry_id": null,
                "message": { "role": "user", "content": [{ "type": "text", "text": "earlier context" }] }
            });
            std::fs::write(
                sess_dir.join("2026-01-01T00-00-00_resume.jsonl"),
                format!("{header}\n{msg}\n"),
            )
            .unwrap();

            // 2. Start plain mode with `--resume` (picker) + initial prompt.
            let ui = UiShared::new();
            let (tx, rx) = mpsc::unbounded_channel();
            *ui.tx.write().unwrap() = Some(tx);
            let host = Host::with_ui(
                HostOptions {
                    cwd: work.path().to_path_buf(),
                    mode: Mode::Tui,
                    config: serde_json::json!({
                        "model": "faux/echo",
                        "plugins": {
                            "permissions": { "enabled": false },
                            "onboarding": { "enabled": false, "plugins": false },
                            "provider-faux": { "script_json": serde_json::json!([{ "text": "resumed-reply" }]).to_string() }
                        }
                    }),
                    load_init: true,
                    project_trusted: false,
                    args: serde_json::json!({ "resume": "" }),
                    no_user_plugins: false,
                },
                ui.clone(),
            )
            .await
            .unwrap();

            // Record whether any agent request fired before we answer the resume picker.
            host.lua()
                .load(
                    r#"
                        mare.g.picker_answered = false
                        mare.g.req_before_pick = false
                        mare.g.req_count = 0
                        mare.on("turn/started", function()
                            mare.g.req_count = (mare.g.req_count or 0) + 1
                            if not mare.g.picker_answered then
                                mare.g.req_before_pick = true
                            end
                        end)
                        "#,
                )
                .exec()
                .unwrap();

            let (mut in_tx, in_rx) = tokio::io::duplex(256);
            let mut out = LiveOut::default();
            let out_probe = out.clone();
            let h_probe = host.clone();
            tokio::task::spawn_local(async move {
                // Wait until the resume picker has actually rendered instead of racing a fixed sleep.
                let picker_deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                while std::time::Instant::now() < picker_deadline {
                    if out_probe.text().contains("Resume session") {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                // Hold the resume picker open briefly so any concurrent h.submit race fires first.
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                let _ = h_probe.lua().load("mare.g.picker_answered = true").exec();
                use tokio::io::AsyncWriteExt;
                let _ = in_tx.write_all(b"1\n").await;
                let _ = in_tx.flush().await;
                // Wait for the initial prompt's turn to complete, then send EOF.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                while std::time::Instant::now() < deadline {
                    let count: i64 = h_probe.lua().load("return mare.g.req_count or 0").eval().unwrap_or(0);
                    if count > 0 {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                drop(in_tx);
            });

            let _ = drive(
                host.clone(),
                ui,
                rx,
                tokio::io::BufReader::new(in_rx),
                &mut out,
                Some("after resume".into()),
                true,
            )
            .await;

            let rendered = out.text();
            assert!(rendered.contains("Resume session"), "resume picker must open in plain mode:\n{rendered}");
            let req_before_pick: bool = host.lua().load("return mare.g.req_before_pick == true").eval().unwrap();
            let req_count: i64 = host.lua().load("return mare.g.req_count or 0").eval().unwrap();
            let final_id = host.kernel.event_log().session_identity().0;
            assert!(
                !req_before_pick,
                "initial prompt must NOT race ahead of app/ready resume picker"
            );
            assert_eq!(req_count, 1, "initial prompt must run once after resume picker completes");
            let ready: bool = host.lua().load("return mare.app.ready()").eval().unwrap();
            assert!(ready, "mare.app.ready() must be true once startup has completed");
            assert_eq!(
                final_id.as_deref(),
                Some(saved_id.as_str()),
                "initial prompt must land on resumed session {saved_id}, got {final_id:?}"
            );
            host.shutdown().await;
            let _ = mare_store::index::close_idle(&home.path().join("state/sessions"));

            // 3. When `--continue` finds no session and sets `resume_error`, the initial prompt must be skipped.
            let empty_work = tempfile::tempdir().unwrap();
            let ui2 = UiShared::new();
            let (tx2, rx2) = mpsc::unbounded_channel();
            *ui2.tx.write().unwrap() = Some(tx2);
            let host2 = Host::with_ui(
                HostOptions {
                    cwd: empty_work.path().to_path_buf(),
                    mode: Mode::Tui,
                    config: serde_json::json!({
                        "model": "faux/echo",
                        "plugins": {
                            "permissions": { "enabled": false },
                            "onboarding": { "enabled": false, "plugins": false },
                            "provider-faux": { "script_json": serde_json::json!([{ "text": "should-not-run" }]).to_string() }
                        }
                    }),
                    load_init: true,
                    project_trusted: false,
                    args: serde_json::json!({ "continue": true }),
                    no_user_plugins: false,
                },
                ui2.clone(),
            )
            .await
            .unwrap();
            host2
                .lua()
                .load(
                    r#"
                        mare.g.req_count = 0
                        mare.on("turn/started", function() mare.g.req_count = mare.g.req_count + 1 end)
                        "#,
                )
                .exec()
                .unwrap();
            let mut out2 = Vec::new();
            let _ = drive(
                host2.clone(),
                ui2,
                rx2,
                tokio::io::empty(),
                &mut out2,
                Some("must be skipped".into()),
                false,
            )
            .await;
            assert!(
                crate::headless::resume_error(&host2).await.is_some(),
                "test precondition: --continue in empty dir must set resume_error"
            );
            let req_count2: i64 = host2.lua().load("return mare.g.req_count or 0").eval().unwrap();
            assert_eq!(req_count2, 0, "initial prompt must be skipped when resume_error is present");
            host2.shutdown().await;
        })
        .await;
}

/// Regression for #1034: plain mode must run `Host::settle_trust()` so `trust_default = "trust"`
/// settles pending trust, `trust/resolve` fires for already-saved trusted dirs (and can revoke),
/// and interactive trust prompts work through `UiCmd::Select`.
#[tokio::test(flavor = "current_thread")]
async fn plain_mode_settles_trust_default_trust_resolve_and_interactive_prompt() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _lock = crate::HOST_TEST_LOCK.lock().await;

            // (a) `trust_default = "trust"` settles pending trust in plain mode and loads `.mare/init.lua`.
            {
                let home = tempfile::tempdir().unwrap();
                let _home = ScopedHome::set(home.path());
                let project = tempfile::tempdir().unwrap();
                std::fs::create_dir_all(home.path().join("config")).unwrap();
                std::fs::write(
                    home.path().join("config/init.lua"),
                    "mare.setup { trust_default = 'trust', plugins = { onboarding = { enabled = false, plugins = false } } }\n",
                )
                .unwrap();
                std::fs::create_dir_all(project.path().join(".mare")).unwrap();
                std::fs::write(
                    project.path().join(".mare/init.lua"),
                    "mare.g.plain_default_trusted = true\n",
                )
                .unwrap();

                let ui = UiShared::new();
                let (tx, rx) = mpsc::unbounded_channel();
                *ui.tx.write().unwrap() = Some(tx);
                let host = Host::with_ui(
                    HostOptions {
                        cwd: project.path().to_path_buf(),
                        mode: Mode::Tui,
                        config: serde_json::json!({}),
                        load_init: true,
                        project_trusted: false,
                        args: serde_json::json!({
                            "trust_source": "pending",
                            "trust_pending": true,
                            "no_session": true
                        }),
                        no_user_plugins: false,
                    },
                    ui.clone(),
                )
                .await
                .unwrap();
                let mut out = Vec::new();
                let _ = drive(host.clone(), ui, rx, tokio::io::empty(), &mut out, None, false).await;
                assert!(host.is_project_trusted(), "trust_default = 'trust' must settle pending trust in plain mode");
                let loaded: bool =
                    host.lua().load("return mare.g.plain_default_trusted == true").eval().unwrap();
                assert!(loaded, ".mare/init.lua must load after trust_default settles in plain mode");
                host.shutdown().await;
            }

            // (b) `trust/resolve` fires for already-saved trusted directories in plain mode and can revoke trust.
            {
                let home = tempfile::tempdir().unwrap();
                let _home = ScopedHome::set(home.path());
                let project = tempfile::tempdir().unwrap();
                std::fs::create_dir_all(home.path().join("config/plugins")).unwrap();
                std::fs::write(
                    home.path().join("config/init.lua"),
                    "mare.setup { plugins = { onboarding = { enabled = false, plugins = false } } }\n",
                )
                .unwrap();
                std::fs::write(
                    home.path().join("config/plugins/revoke-trust.lua"),
                    r#"
return {
    name = "revoke-trust",
    apply = function(ctx)
        ctx:on("trust/resolve", function(ev)
            mare.g.trust_resolve_fired = true
            mare.g.trust_resolve_saved = ev.saved
            return { decision = false }
        end)
    end,
}
"#,
                )
                .unwrap();
                std::fs::create_dir_all(project.path().join(".mare")).unwrap();
                std::fs::write(project.path().join(".mare/init.lua"), "mare.g.saved_proj = true\n").unwrap();

                let ui = UiShared::new();
                let (tx, rx) = mpsc::unbounded_channel();
                *ui.tx.write().unwrap() = Some(tx);
                let host = Host::with_ui(
                    HostOptions {
                        cwd: project.path().to_path_buf(),
                        mode: Mode::Tui,
                        config: serde_json::json!({}),
                        load_init: true,
                        project_trusted: true,
                        args: serde_json::json!({
                            "trust_source": "saved",
                            "no_session": true
                        }),
                        no_user_plugins: false,
                    },
                    ui.clone(),
                )
                .await
                .unwrap();
                assert!(host.is_project_trusted(), "saved trust starts trusted before settle_trust()");
                let mut out = Vec::new();
                let _ = drive(host.clone(), ui, rx, tokio::io::empty(), &mut out, None, false).await;
                let fired: bool = host.lua().load("return mare.g.trust_resolve_fired == true").eval().unwrap();
                assert!(fired, "trust/resolve must fire for saved trusted directories in plain mode");
                assert!(!host.is_project_trusted(), "trust/resolve returning decision=false must revoke trust");
                host.shutdown().await;
            }

            // (c) Interactive `ask_trust` routes through plain mode's `UiCmd::Select`.
            {
                let home = tempfile::tempdir().unwrap();
                let _home = ScopedHome::set(home.path());
                let project = tempfile::tempdir().unwrap();
                std::fs::create_dir_all(home.path().join("config")).unwrap();
                std::fs::write(
                    home.path().join("config/init.lua"),
                    "mare.setup { trust_default = 'ask', plugins = { onboarding = { enabled = false, plugins = false } } }\n",
                )
                .unwrap();
                std::fs::create_dir_all(project.path().join(".mare")).unwrap();
                std::fs::write(project.path().join(".mare/init.lua"), "mare.g.plain_asked_trusted = true\n")
                    .unwrap();

                let ui = UiShared::new();
                let (tx, rx) = mpsc::unbounded_channel();
                *ui.tx.write().unwrap() = Some(tx);
                let host = Host::with_ui(
                    HostOptions {
                        cwd: project.path().to_path_buf(),
                        mode: Mode::Tui,
                        config: serde_json::json!({ "locale": "en" }),
                        load_init: true,
                        project_trusted: false,
                        args: serde_json::json!({
                            "trust_source": "pending",
                            "trust_pending": true,
                            "no_session": true
                        }),
                        no_user_plugins: false,
                    },
                    ui.clone(),
                )
                .await
                .unwrap();
                let mut out = Vec::new();
                // Answer "2" ("Trust this session only") to the "Trust this folder?" select prompt.
                let _ = drive(host.clone(), ui, rx, &b"2\n"[..], &mut out, None, true).await;
                let rendered = String::from_utf8_lossy(&out);
                assert!(rendered.contains("Trust this folder?"), "trust prompt must appear in plain output:\n{rendered}");
                assert!(host.is_project_trusted(), "answering trust prompt must trust the project");
                let loaded: bool =
                    host.lua().load("return mare.g.plain_asked_trusted == true").eval().unwrap();
                assert!(loaded, ".mare/init.lua must load after answering trust prompt");
                host.shutdown().await;
            }
        })
        .await;
}

/// Piped or early stdin lines in plain mode must wait until startup (`-c` / `--resume`) completes
/// instead of submitting onto a fresh session while `app/ready` is still resuming.
#[tokio::test(flavor = "current_thread")]
async fn plain_early_stdin_waits_for_continue_resume_before_submitting() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _lock = crate::HOST_TEST_LOCK.lock().await;
            let home = tempfile::tempdir().unwrap();
            let _home = ScopedHome::set(home.path());
            let work = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(home.path().join("config")).unwrap();
            std::fs::write(
                home.path().join("config/init.lua"),
                "mare.setup { model = 'faux/echo', plugins = { permissions = { enabled = false }, onboarding = { enabled = false, plugins = false } } }\n",
            )
            .unwrap();

            let saved_id = "saved-early-s1".to_string();
            let sess_dir = home.path().join("state/sessions").join(mare_store::cwd_slug(work.path()));
            std::fs::create_dir_all(&sess_dir).unwrap();
            let header = serde_json::json!({
                "type": "session",
                "version": mare_store::CURRENT_VERSION,
                "session_id": saved_id,
                "cwd": work.path()
            });
            let msg = serde_json::json!({
                "type": "message",
                "entry_id": "old-1",
                "parent_entry_id": null,
                "message": { "role": "user", "content": [{ "type": "text", "text": "earlier context" }] }
            });
            std::fs::write(
                sess_dir.join("2026-01-01T00-00-00_early.jsonl"),
                format!("{header}\n{msg}\n"),
            )
            .unwrap();

            let ui = UiShared::new();
            let (tx, rx) = mpsc::unbounded_channel();
            *ui.tx.write().unwrap() = Some(tx);
            let host = Host::with_ui(
                HostOptions {
                    cwd: work.path().to_path_buf(),
                    mode: Mode::Tui,
                    config: serde_json::json!({
                        "model": "faux/echo",
                        "plugins": {
                            "permissions": { "enabled": false },
                            "onboarding": { "enabled": false, "plugins": false },
                            "provider-faux": { "script_json": serde_json::json!([{ "text": "resumed-early-reply" }]).to_string() }
                        }
                    }),
                    load_init: true,
                    project_trusted: false,
                    args: serde_json::json!({ "continue": true }),
                    no_user_plugins: false,
                },
                ui.clone(),
            )
            .await
            .unwrap();

            host.lua()
                .load(
                    r#"
                        mare.g.req_count = 0
                        mare.g.req_before_ready = false
                        mare.g.req_session_id = nil
                        mare.on("app/ready", function()
                            -- Keep startup in flight long enough for early stdin to arrive first.
                            mare.task.sleep(250)
                        end)
                        mare.on("turn/started", function()
                            mare.g.req_count = (mare.g.req_count or 0) + 1
                            if not mare.app.ready() then
                                mare.g.req_before_ready = true
                            end
                        end)
                        "#,
                )
                .exec()
                .unwrap();

            let (mut in_tx, in_rx) = tokio::io::duplex(256);
            {
                use tokio::io::AsyncWriteExt;
                in_tx.write_all(b"early prompt\n").await.unwrap();
                in_tx.flush().await.unwrap();
            }
            let h_probe = host.clone();
            tokio::task::spawn_local(async move {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                while std::time::Instant::now() < deadline {
                    let count: i64 = h_probe.lua().load("return mare.g.req_count or 0").eval().unwrap_or(0);
                    if count > 0 {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                drop(in_tx);
            });

            let mut out = Vec::new();
            let _ = drive(
                host.clone(),
                ui,
                rx,
                tokio::io::BufReader::new(in_rx),
                &mut out,
                None,
                true,
            )
            .await;

            let req_before_ready: bool = host.lua().load("return mare.g.req_before_ready == true").eval().unwrap();
            let req_count: i64 = host.lua().load("return mare.g.req_count or 0").eval().unwrap();
            let final_id = host.kernel.event_log().session_identity().0;
            assert!(!req_before_ready, "early stdin must not start a turn before app/ready finishes");
            assert_eq!(req_count, 1, "early stdin must run once after startup completes");
            assert_eq!(
                final_id.as_deref(),
                Some(saved_id.as_str()),
                "early stdin must land on resumed session {saved_id}, got {final_id:?}"
            );
            host.shutdown().await;
        })
        .await;
}
