//! Startup: input held back while the resume picker or project trust settles.

use super::*;

#[tokio::test]
async fn startup_input_stays_in_the_editor_until_the_resume_picker_settles() {
    local(async {
        let env = TestEnv::new().await;
        env.write_session(
            "2026-01-01T00-00-00_resume.jsonl",
            &[json!({ "type": "message", "id": "old-1", "parent": null,
                "message": { "role": "user", "content": [{ "type": "text", "text": "earlier context" }] } })],
        );
        let mut opts = env.host().faux(json!([])).args(json!({ "resume": "" })).opts;
        opts.mode = Mode::Tui;
        let mut vt = OwnedVt::new(env, opts, 80, 24).await;
        vt.type_str("typed early");
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        let mut parser = vt100::Parser::new(nz(24), nz(80), 2000);
        pump_until(&mut vt, &mut parser, "resume picker did not open", |_, s| s.contains("Resume session")).await;
        assert_eq!(vt.turns_ended(), 0, "nothing is sent before the session is selected");
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "startup did not finish", |vt, _| !vt.starting()).await;
        settle(&mut vt, &mut parser).await;
        assert_eq!(vt.turns_ended(), 0, "the refused prompt is not sent once startup is ready");
        assert_eq!(vt.editor_text(), "typed early", "the text stays in the input box");
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "the prompt never ran", |vt, _| vt.turns_ended() > 0).await;
        global(&vt.host, "AG", vt.host.service_table("agent").unwrap());
        let messages: String = eval(&vt.host, "return mare.json.encode(AG:list_messages().data)").await;
        assert!(messages.contains("earlier context") && messages.contains("typed early"), "{messages}");
        vt.host.shutdown().await;
    })
    .await
}

/// Enter while startup is still in progress (here: the trust question) sends nothing and holds
/// nothing (pi `handleStartupSubmit`): the text stays and a notice says why.
#[tokio::test]
async fn startup_input_is_not_sent_while_project_trust_is_undecided() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join(".mare")).unwrap();
        std::fs::write(env.cwd.join(".mare/init.lua"), "mare.setup { notify = 'never' }").unwrap();
        let mut opts = env
            .host()
            .faux(json!([]))
            .config(json!({ "plugins": { "onboarding": { "extras": false } } }))
            .args(json!({ "trust_pending": true }))
            .opts;
        opts.mode = Mode::Tui;
        let mut vt = OwnedVt::new(env, opts, 80, 24).await;
        vt.type_str("typed while trusting");
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        let mut parser = vt100::Parser::new(nz(24), nz(80), 2000);
        pump_until(&mut vt, &mut parser, "trust dialog did not open", |_, s| s.contains("Trust this folder?")).await;
        assert_eq!(vt.turns_ended(), 0, "prompt ran before trust was decided");
        vt.key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "startup did not finish", |vt, _| !vt.starting()).await;
        pump_until(&mut vt, &mut parser, "the notice", |_, s| s.contains("not sent: startup is still")).await;
        settle(&mut vt, &mut parser).await;
        assert_eq!(vt.turns_ended(), 0, "nothing is sent on its own once startup is ready");
        assert_eq!(vt.editor_text(), "typed while trusting");
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "the prompt never ran", |vt, _| vt.turns_ended() > 0).await;
        global(&vt.host, "AG", vt.host.service_table("agent").unwrap());
        let messages: String = eval(&vt.host, "return mare.json.encode(AG:list_messages().data)").await;
        assert!(messages.contains("typed while trusting"), "{messages}");
        vt.host.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn startup_input_is_not_sent_when_resume_fails() {
    local(async {
        let env = TestEnv::new().await;
        let mut opts = env.host().faux(json!([])).args(json!({ "continue": true })).opts;
        opts.mode = Mode::Tui;
        let mut vt = OwnedVt::new(env, opts, 80, 24).await;
        vt.type_str("must not be sent");
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        let mut parser = vt100::Parser::new(nz(24), nz(80), 2000);
        pump_until(&mut vt, &mut parser, "missing startup error", |_, s| s.contains("Startup blocked")).await;
        assert_eq!(vt.turns_ended(), 0, "prompt ran despite failed resume");
        assert_eq!(vt.editor_text(), "must not be sent", "the text stays in the input box");
        global(&vt.host, "AG", vt.host.service_table("agent").unwrap());
        let messages: String = eval(&vt.host, "return mare.json.encode(AG:list_messages().data)").await;
        assert!(!messages.contains("must not be sent"), "{messages}");
        vt.host.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn startup_input_is_not_sent_when_trusted_project_config_fails() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join(".mare")).unwrap();
        std::fs::write(env.cwd.join(".mare/init.lua"), "this is not valid lua!").unwrap();
        let mut opts = env.host().user_config(false).faux(json!([])).args(json!({ "trust_pending": true })).opts;
        opts.mode = Mode::Tui;
        let mut vt = OwnedVt::new(env, opts, 80, 24).await;
        vt.type_str("must wait for trust");
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        let mut parser = vt100::Parser::new(nz(24), nz(80), 2000);
        pump_until(&mut vt, &mut parser, "missing trust dialog", |_, s| s.contains("Trust this folder?")).await;
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "missing startup error", |_, s| s.contains("Startup blocked")).await;
        assert_eq!(vt.turns_ended(), 0, "prompt ran despite failed project config");
        assert_eq!(vt.editor_text(), "must wait for trust");
        vt.host.shutdown().await;
    })
    .await
}

/// A few more frames: anything that would start on its own has had the chance to.
async fn settle(vt: &mut Vt, parser: &mut vt100::Parser) {
    for _ in 0..10 {
        vt.frame().await;
        parser.process(&vt.output());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A read-only view (`-r` of a session another process holds) shows as a status-bar badge
/// plus one notice, and a turn in it raises no error card.
#[tokio::test]
async fn a_read_only_view_shows_a_badge_and_no_error_per_turn() {
    local(async {
        let mut lock = None;
        let script = json!([{ "text": "an answer" }]);
        let mut t = Term::build(script, json!({}), json!({ "resume": "s1" }), 160, 30, |env| {
            let p = env.write_session("2026-01-01T00-00-00_locked.jsonl", &[msg("m1", None, "user", "hello")]);
            let f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(mare_store::lock_path(&p))
                .unwrap();
            f.try_lock().unwrap();
            lock = Some(f);
        })
        .await;
        t.until("the choice", |s| s.contains("View read-only")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the badge and the notice", |s| s.contains("read-only view") && s.contains("back up or repair")).await;
        assert!(t.screen().contains(" read-only "), "the status-bar badge: {}", t.screen());
        t.submit("go").await;
        t.idle().await;
        let screen = t.screen();
        assert!(screen.contains("an answer") && screen.contains(" read-only "), "{screen}");
        assert!(!screen.contains("Error") && !screen.contains("write failed"), "{screen}");
        drop(lock);
    })
    .await
}

/// `mare -r` with the picker cancelled starts a new session: nothing is blocked (a cancelled
/// picker is not a failed startup), and the text typed meanwhile is sent with Enter.
#[tokio::test]
async fn cancelled_resume_picker_starts_a_new_session() {
    local(async {
        let env = TestEnv::new().await;
        env.write_session(
            "2026-01-01T00-00-00_resume.jsonl",
            &[json!({ "type": "message", "id": "old-1", "parent": null,
                "message": { "role": "user", "content": [{ "type": "text", "text": "earlier context" }] } })],
        );
        let mut opts = env.host().faux(json!([])).args(json!({ "resume": "" })).opts;
        opts.mode = Mode::Tui;
        let mut vt = OwnedVt::new(env, opts, 80, 24).await;
        vt.type_str("after cancel");
        let mut parser = vt100::Parser::new(nz(24), nz(80), 2000);
        pump_until(&mut vt, &mut parser, "resume picker did not open", |_, s| s.contains("Resume session")).await;
        vt.key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "startup did not finish", |vt, _| !vt.starting()).await;
        assert!(!parser.screen().contents().contains("Startup blocked"), "{}", parser.screen().contents());
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "the prompt never ran", |vt, _| vt.turns_ended() > 0).await;
        global(&vt.host, "AG", vt.host.service_table("agent").unwrap());
        let messages: String = eval(&vt.host, "return mare.json.encode(AG:list_messages().data)").await;
        assert!(messages.contains("after cancel") && !messages.contains("earlier context"), "{messages}");
        vt.host.shutdown().await;
    })
    .await
}

/// `mare -r` with no session to pick: a new session, input not blocked.
#[tokio::test]
async fn resume_picker_without_sessions_starts_a_new_session() {
    local(async {
        let env = TestEnv::new().await;
        let mut opts = env.host().faux(json!([])).args(json!({ "resume": "" })).opts;
        opts.mode = Mode::Tui;
        let mut vt = OwnedVt::new(env, opts, 80, 24).await;
        let mut parser = vt100::Parser::new(nz(24), nz(80), 2000);
        pump_until(&mut vt, &mut parser, "startup did not finish", |vt, _| !vt.starting()).await;
        vt.type_str("nothing to resume");
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "the prompt never ran", |vt, _| vt.turns_ended() > 0).await;
        assert!(!parser.screen().contents().contains("Startup blocked"), "{}", parser.screen().contents());
        assert!(crate_resume_error(&vt).await.is_none());
        vt.host.shutdown().await;
    })
    .await
}

/// A blocked startup never traps the input: slash commands still run, prompts are refused (the
/// text stays, the notice says what failed and how to fix it), and a `/new` that fixes what
/// blocked it (here `-c` with nothing to continue) sends nothing on its own (pi). Lifting the
/// block finishes startup: `ui/ready`, which the failure stopped before, is sent exactly once.
#[tokio::test]
async fn blocked_startup_runs_slash_commands_and_new_unblocks_it() {
    local(async {
        let env = TestEnv::new().await;
        let mut opts = env.host().faux(json!([])).args(json!({ "continue": true })).opts;
        opts.mode = Mode::Tui;
        let mut vt = OwnedVt::new(env, opts, 80, 24).await;
        let mut parser = vt100::Parser::new(nz(24), nz(80), 2000);
        pump_until(&mut vt, &mut parser, "missing startup error", |_, s| s.contains("Startup blocked")).await;
        vt.type_str("refused prompt");
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        settle(&mut vt, &mut parser).await;
        assert_eq!(vt.turns_ended(), 0, "prompt ran despite failed resume");
        assert_eq!(vt.editor_text(), "refused prompt", "the text stays in the input box");
        assert!(
            parser.screen().contents().contains("prompts are not sent until then"),
            "{}",
            parser.screen().contents()
        );
        assert!(crate_resume_error(&vt).await.is_some());
        expose(&vt.host);
        exec(&vt.host, "UI_READY = 0; C.cordis:on('ui/ready', function() UI_READY = UI_READY + 1 end)").await;
        vt.key(KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL));
        vt.type_str("/new");
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "/new did not lift the block", |_, s| s.contains("Startup unblocked")).await;
        assert!(crate_resume_error(&vt).await.is_none());
        settle(&mut vt, &mut parser).await;
        assert_eq!(vt.turns_ended(), 0, "nothing is sent when the block lifts");
        vt.type_str("after new");
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "the prompt never ran", |vt, _| vt.turns_ended() > 0).await;
        assert_eq!(eval::<i64>(&vt.host, "return UI_READY").await, 1, "ui/ready once the block lifted");
        global(&vt.host, "AG", vt.host.service_table("agent").unwrap());
        let messages: String = eval(&vt.host, "return mare.json.encode(AG:list_messages().data)").await;
        assert!(messages.contains("after new") && !messages.contains("refused prompt"), "{messages}");
        vt.host.shutdown().await;
    })
    .await
}

/// The welcome banner is in the transcript exactly once and shows the model: it is drawn before
/// the provider plugins register, and `trust_default = "trust"` re-runs init.lua (reloading
/// plugins) before `app/ready`.
#[tokio::test]
async fn the_welcome_banner_is_shown_once_with_the_model() {
    local(async {
        let mut env = TestEnv::new().await;
        env.color_terminal();
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.setup { model = 'faux/echo', trust_default = 'trust' }\nmare.plugin('provider-faux', {})",
        )
        .unwrap();
        let mut opts = env.host().user_config(false).args(json!({ "trust_pending": true })).opts;
        opts.mode = Mode::Tui;
        let vt = OwnedVt::new(env, opts, 100, 40).await;
        let mut t = Term { owned: vt, parser: vt100::Parser::new(nz(40), nz(100), 2000), ended: 0 };
        while t.vt.starting() {
            t.step().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let all = t.history();
        assert_eq!(all.matches("/help · ! bash").count(), 1, "one banner:\n{all}");
        assert!(!all.contains("no model configured"), "the banner shows the model:\n{all}");
        assert!(all.contains("faux/echo"), "the selected model is in the banner:\n{all}");
    })
    .await
}

/// A startup refusal can remain in scrollback while a retry Enter is already completing a
/// different, config-blocked request. A channel holds that request's real `turn/completed` boundary.
#[tokio::test]
async fn a_startup_refusal_is_not_the_retried_config_refusal() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), "error('BROKEN config line')").unwrap();
        let mut opts = env
            .host()
            .user_config(false)
            .faux(json!([]))
            .config(json!({ "logo": false, "plugins": { "onboarding": { "extras": false } } }))
            .opts;
        opts.mode = Mode::Tui;
        let mut vt = OwnedVt::new(env, opts, 100, 30).await;
        expose(&vt.host);
        exec(
            &vt.host,
            r#"
            END_ENTERED_TX, END_ENTERED_RX = mare.task.channel()
            END_RELEASE_TX, END_RELEASE_RX = mare.task.channel()
            C.cordis:on("turn/completed", function(res)
                if res.not_sent then
                    assert(END_ENTERED_TX:send(true))
                    assert(END_RELEASE_RX:recv())
                end
            end, { prepend = true })
        "#,
        )
        .await;
        vt.type_str("hello");
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        let mut parser = vt100::Parser::new(nz(30), nz(100), 2000);
        pump_until(&mut vt, &mut parser, "startup and its refusal", |vt, s| {
            !vt.starting() && s.contains("not sent: startup is still")
        })
        .await;
        assert_eq!(vt.editor_text(), "hello");
        // This is p.prompt's retry Enter after startup finishes, while its old notice is
        // still sufficient for the previous contains("not sent:") predicate.
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        assert!(
            tokio::time::timeout(WAIT, eval::<bool>(&vt.host, "return END_ENTERED_RX:recv()"))
                .await
                .expect("the retried request did not reach turn/completed")
        );
        vt.frame().await;
        parser.process(&vt.output());
        let stale = parser.screen().contents();
        assert!(stale.contains("not sent:"), "the previous observation was already satisfied");
        assert!(!crate::suite::tui_pty::config_refusal_restored(&stale));
        assert!(vt.busy(), "the new request has not published its end state");
        assert_eq!(vt.editor_text(), "");
        // The current config refusal is held by a channel, so the old startup notice cannot
        // let the fixture start its quit keys. Releasing it publishes the actual restored state.
        exec(&vt.host, "assert(END_RELEASE_TX:send(true))").await;
        pump_until(&mut vt, &mut parser, "the config refusal and restored draft", |_, s| {
            crate::suite::tui_pty::config_refusal_restored(s)
        })
        .await;
        assert!(!vt.busy());
        assert_eq!(vt.editor_text(), "hello");
        // The unchanged three-key contract: clear the restored draft, arm, then quit.
        vt.key(KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL));
        vt.key(KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL));
        vt.key(KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL));
        assert!(vt.quit_requested(), "the original three presses did not quit");
    })
    .await;
}
