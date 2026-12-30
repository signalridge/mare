//! Command × session-state TUI screen matrix (faux provider, real in-process TUI).
//!
//! Runs every built-in slash command and key entry point across 5 session states
//! (`Empty`, `AfterTurn`, `MidStream`, `AfterCompaction`, `AfterResume`), asserting user-visible
//! screen properties and global screen invariants.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionState {
    Empty,
    AfterTurn,
    MidStream,
    AfterCompaction,
    AfterResume,
}

impl SessionState {
    const ALL: [Self; 5] = [Self::Empty, Self::AfterTurn, Self::MidStream, Self::AfterCompaction, Self::AfterResume];

    fn label(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::AfterTurn => "after_turn",
            Self::MidStream => "mid_stream",
            Self::AfterCompaction => "after_compaction",
            Self::AfterResume => "after_resume",
        }
    }
}

const SESSION_RESET_COMMANDS: &[&str] = &["/new"];
const SIDE_COMMANDS: &[&str] = &["/side", "/btw"];
// Every cell starts a fresh host, so each list gets its own test per state: all 18 commands in one
// test run into the per-test time limit on Windows runners.
const SESSION_HISTORY_COMMANDS: &[&str] =
    &["/compact", "/rewind", "/diff", "/undo", "/retry", "/tree", "/fork", "/clone", "/continue"];
const SESSION_MANAGE_COMMANDS: &[&str] = &[
    "/resume",
    "/model",
    "/name matrix-run",
    "/label matrix-tag",
    "/delete",
    "/session",
    "/init",
    "/export",
    "/reload",
];
const INFO_AND_PICKER_COMMANDS: &[&str] = &[
    "/help",
    "/status",
    "/config",
    "/commands",
    "/skills",
    "/show-reasoning",
    "/tui",
    "/effort",
    "/env",
    "/fast",
    "/doctor",
    "/theme",
    "/language",
    "/terminal-setup",
    "/memory",
    "/hotkeys",
    "/login",
    "/logout",
    "/add-dir",
    "/debug",
    "/report",
    "/context",
    "/plugins",
    "/news",
    "/mcp",
    "/web",
    "/usage",
    "/statusline",
    "/profile",
    "/lua 6 * 7",
    "/jobs",
    "/review",
    "/permission",
    "/yolo",
    "/approval",
    "/notifications",
    "/copy",
    "/earlier",
];
const AGENTS_COMMAND: &str = "/agents";
const ARCHIVE_COMMAND: &str = "/archive";
const EXIT_COMMAND: &str = "/exit";

fn state_script(state: SessionState, extra_turns: &[Value]) -> Value {
    let mut turns = match state {
        SessionState::Empty => vec![],
        SessionState::AfterTurn => vec![json!({ "text": "matrix reply" })],
        SessionState::MidStream => vec![json!({
            "text": "stream chunk alpha\n\nstream chunk beta\n\nstream chunk gamma\n\nstream chunk delta\n\nSTREAM_DONE",
            "delay_ms": 250
        })],
        SessionState::AfterCompaction => {
            let a1 = format!("compacted turn one {}", "work ".repeat(800));
            vec![
                json!({ "text": a1 }),
                json!({ "text": "compacted turn two" }),
                json!({ "text": "## Summary\nCompacted summary text." }),
            ]
        }
        SessionState::AfterResume => vec![],
    };
    turns.extend(extra_turns.iter().cloned());
    Value::Array(turns)
}

async fn setup_state(state: SessionState, extra_turns: &[Value], extra_config: Value) -> Term {
    let mut cfg = json!({
        "logo": true,
        "plugins": {
            "permissions": { "enabled": true },
            "onboarding": { "plugins": false, "extras": false },
            "compact": { "keep_recent_tokens": 100, "recent_user_tokens": 0 }
        }
    });
    merge(&mut cfg, extra_config);
    let script = state_script(state, extra_turns);
    let args = if state == SessionState::AfterResume { json!({ "resume": "s1" }) } else { json!({}) };
    let mut t = Term::with_all_builtins(script, cfg, args, 100, 30, |env| {
        env.set_var("MARE_TEST_CLIPBOARD", "osc52");
        if state == SessionState::AfterResume {
            env.write_session(
                "2026-01-01T00-00-00_matrix.jsonl",
                &[msg("m1", None, "user", "resumed prompt"), msg("m2", Some("m1"), "assistant", "resumed reply")],
            );
        }
    })
    .await;

    t.until_vt("startup settled", |t| !t.vt.starting()).await;

    match state {
        SessionState::Empty => {
            t.until("welcome banner", invariants::has_welcome_banner).await;
        }
        SessionState::AfterTurn => {
            t.submit("matrix prompt").await;
            t.idle().await;
            t.until("matrix reply visible", |s| s.contains("matrix reply")).await;
        }
        SessionState::MidStream => {
            t.submit("stream prompt").await;
            t.until_vt("stream started", |t| t.vt.busy() && t.vt.live_source().contains("stream chunk alpha")).await;
        }
        SessionState::AfterCompaction => {
            t.submit("first long turn").await;
            t.idle().await;
            let keep_turn_two = format!("second long turn {}", "keep ".repeat(200));
            t.submit(&keep_turn_two).await;
            t.idle().await;
            t.submit("/compact").await;
            t.until_vt("compaction settled", |t| !t.vt.busy() && t.history().contains("Compacted")).await;
        }
        SessionState::AfterResume => {
            t.until("resumed reply visible", |s| s.contains("resumed reply")).await;
        }
    }
    t.vt.dismiss_notices();
    t.step().await;
    expose(&t.vt.host);
    exec(
        &t.vt.host,
        r#"
        LAST_CMD_OUTCOME = nil
        LAST_COPY_OUTCOME = nil
        C.cordis:on("input/submit", function(ev)
            if type(ev.text) == "string" and ev.text:sub(1, 1) == "/" then
                LAST_CMD_OUTCOME = {
                    text = ev.text,
                    handled = ev.handled == true,
                    ok = type(ev.result) == "table" and ev.result.ok == true,
                    message = type(ev.result) == "table" and type(ev.result.message) == "string" and ev.result.message or "",
                }
            end
        end)
        C.cordis:on("copy/completed", function(ev)
            LAST_COPY_OUTCOME = {
                ok = ev.ok == true,
                method = type(ev.method) == "string" and ev.method or "",
                bytes = tonumber(ev.bytes) or 0,
            }
        end)
        "#,
    )
    .await;
    t
}

fn check_no_lua_or_error_chrome(screen: &str) -> Result<(), String> {
    let normalized: String = screen.replace('│', " ").split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.contains("traceback") {
        return Err(format!("Lua traceback visible on screen:\n{screen}"));
    }
    Ok(())
}

async fn assert_input_usable(t: &mut Term, wait_idle: bool) -> Result<(), String> {
    if t.vt.quit_requested() {
        return Err(format!("unexpected quit requested before input probe:\n{}", t.screen()));
    }
    if wait_idle && t.vt.busy() {
        let end = Instant::now() + WAIT;
        while t.vt.busy() {
            if Instant::now() >= end {
                return Err(format!("busy turn never finished before input probe:\n{}", t.screen()));
            }
            t.step().await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }
    // Dismiss any open modal/overlay first.
    for _ in 0..3 {
        if !t.vt.has_modal() && !t.vt.transcript_open() {
            break;
        }
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
    }
    if t.vt.has_modal() || t.vt.transcript_open() {
        return Err(format!("could not close overlay/modal to reach editor:\n{}", t.screen()));
    }
    let existing = t.vt.editor_text();
    if !existing.is_empty() {
        t.ctrl('u');
        t.step().await;
    }
    t.vt.type_str("ok");
    t.step().await;
    let got = t.vt.editor_text();
    if got != "ok" {
        return Err(format!("editor input box unusable (got {got:?}):\n{}", t.screen()));
    }
    t.ctrl('u');
    t.step().await;
    Ok(())
}

fn assert_matrix_cell(cell_name: &str, state: SessionState, result: Result<(), String>) {
    if let Err(err) = result {
        panic!("matrix cell [{cell_name} @ {}] failed:\n{err}", state.label());
    }
}

#[derive(Clone)]
struct CommandSnapshot {
    forty_twos: usize,
    compacted_count: usize,
    followups: usize,
}

impl CommandSnapshot {
    fn capture(t: &mut Term) -> Self {
        let hist = t.history();
        Self {
            forty_twos: hist.matches("42").count(),
            compacted_count: hist.matches("Compacted").count(),
            followups: hist.matches("followup reply").count(),
        }
    }
}

fn permission_badge(screen: &str) -> Option<&'static str> {
    let last = screen.lines().rfind(|l| !l.trim().is_empty())?;
    ["READ", "AUTO", "FULL", "YOLO"].into_iter().find(|tok| last.contains(tok))
}

async fn run_slash_until(t: &mut Term, cmd: &str, settled: impl Fn(&mut Term) -> bool) {
    exec(&t.vt.host, "LAST_CMD_OUTCOME = nil; LAST_COPY_OUTCOME = nil").await;
    t.vt.type_str(cmd);
    t.key(KeyCode::Enter, Modifiers::NONE);
    t.step().await;
    // Blocking modal commands (`ui.select`, `ui.input`, `ui.confirm`) suspend `submit_draft`
    // until the user answers or cancels the modal, so `has_modal()` also marks settle.
    t.until_vt(&format!("{cmd} settled"), |t| (!t.vt.dispatch_pending() || t.vt.has_modal()) && settled(t)).await;
}

fn command_settled(cmd: &str, state: SessionState, snap: &CommandSnapshot, t: &mut Term) -> bool {
    let notices = t.vt.notice_texts();
    let has_notice_matching = |pat: &str| notices.iter().any(|n| n.contains(pat));
    let busy_refused = has_notice_matching("while a turn is running")
        || has_notice_matching("while a model request is active")
        || has_notice_matching("Wait for the current run to finish")
        || has_notice_matching("A turn is running")
        || has_notice_matching("isn't available");

    let exact_modal_title = match cmd {
        "/help" => Some("Commands"),
        "/status" => Some("Status"),
        "/config" => Some("Configuration"),
        "/commands" => Some("Commands"),
        "/doctor" => Some("Doctor"),
        "/theme" => Some("Theme"),
        "/language" => Some("Language"),
        "/terminal-setup" => Some("Terminal setup"),
        "/hotkeys" => Some("Key bindings"),
        "/login" => Some("Log in"),
        "/add-dir" => Some("Workspace"),
        "/debug" => Some("Debug"),
        "/plugins" => Some("Plugins"),
        "/profile" => Some("Profile"),
        "/notifications" => Some("Notifications"),
        "/session" => Some("Session"),
        "/model" => Some("Select model"),
        _ => None,
    };
    if let Some(title) = exact_modal_title {
        return t.vt.has_modal() && t.screen().contains(title);
    }

    match cmd {
        "/show-reasoning" => has_notice_matching("Reasoning: "),
        "/tui" => has_notice_matching(" mode for this session"),
        "/lua 6 * 7" => t.history().matches("42").count() > snap.forty_twos && notices.is_empty(),
        "/web" => !t.vt.dispatch_pending() && t.vt.editor_text().is_empty(),
        "/reload" => {
            if state == SessionState::MidStream {
                busy_refused
            } else {
                has_notice_matching("Reloaded")
            }
        }
        "/name matrix-run" => has_notice_matching("Session named: matrix-run"),
        "/label matrix-tag" => {
            if state == SessionState::MidStream {
                busy_refused
            } else if state == SessionState::Empty {
                has_notice_matching("Nothing to label yet")
            } else {
                has_notice_matching("Labeled: matrix-tag")
            }
        }
        "/init" => {
            if state == SessionState::MidStream {
                busy_refused
            } else {
                !t.vt.busy() && t.history().matches("followup reply").count() > snap.followups
            }
        }
        "/retry" => {
            if state == SessionState::MidStream {
                busy_refused
            } else if state == SessionState::Empty {
                has_notice_matching("Nothing to retry")
            } else {
                !t.vt.busy() && t.history().matches("followup reply").count() > snap.followups
            }
        }
        "/compact" => {
            if state == SessionState::MidStream {
                t.screen().contains("/compact") && t.screen().contains("queued · /compact --cancel")
            } else {
                t.history().matches("Compacted").count() > snap.compacted_count
                    || has_notice_matching("Compaction skipped: nothing to compact")
            }
        }
        "/export" => has_notice_matching("Exported to") || has_notice_matching("Nothing to export"),
        "/report" => has_notice_matching("Report saved to"),
        "/clone" => {
            if state == SessionState::MidStream {
                busy_refused
            } else if matches!(state, SessionState::Empty | SessionState::AfterResume) {
                has_notice_matching("Cannot fork: source has no recorded completed turn")
            } else {
                has_notice_matching("Cloned session")
            }
        }
        "/fork" => {
            if state == SessionState::MidStream {
                busy_refused
            } else if state == SessionState::Empty {
                has_notice_matching("Nothing to fork yet")
            } else if matches!(state, SessionState::AfterTurn | SessionState::AfterResume) {
                has_notice_matching("No earlier")
            } else {
                has_notice_matching("Forked to new session")
            }
        }
        "/undo" => {
            if state == SessionState::MidStream {
                busy_refused
            } else if state == SessionState::Empty {
                has_notice_matching("Nothing to undo")
            } else {
                t.vt.has_modal() || has_notice_matching("Nothing to undo")
            }
        }
        "/resume" => {
            if state == SessionState::MidStream {
                busy_refused
            } else {
                t.vt.has_modal() || has_notice_matching("session")
            }
        }
        "/continue" => {
            if state == SessionState::MidStream {
                busy_refused
            } else {
                has_notice_matching("Nothing to continue")
            }
        }
        "/delete" => t.vt.has_modal() || has_notice_matching("Nothing saved to delete"),
        "/diff" => {
            t.vt.has_modal()
                || has_notice_matching("No ")
                || has_notice_matching("Nothing")
                || has_notice_matching("changes")
        }
        "/rewind" => {
            t.vt.has_modal()
                || has_notice_matching("No ")
                || has_notice_matching("Nothing")
                || has_notice_matching("rewind")
        }
        "/tree" => {
            if state == SessionState::MidStream {
                busy_refused
            } else {
                t.vt.has_modal() || has_notice_matching("Nothing to navigate yet")
            }
        }
        "/skills" => t.vt.has_modal() || has_notice_matching("Skills: nothing to show"),
        "/effort" => t.vt.has_modal() || has_notice_matching("Effort:") || has_notice_matching("effort"),
        "/fast" => has_notice_matching("has no Fast speed"),
        "/memory" => t.vt.has_modal() || has_notice_matching("Memory") || has_notice_matching("instruction files"),
        "/logout" => t.vt.has_modal() || has_notice_matching("Not logged in"),
        "/context" => t.vt.has_modal() || has_notice_matching("Context"),
        "/news" => {
            t.vt.has_modal()
                || has_notice_matching("news")
                || has_notice_matching("News")
                || has_notice_matching("Release")
        }
        "/mcp" => t.vt.has_modal() || has_notice_matching("MCP"),
        "/usage" => t.vt.has_modal() || has_notice_matching("Usage") || has_notice_matching("usage"),
        "/jobs" => t.vt.has_modal() || has_notice_matching("No background jobs"),
        "/review" => {
            if state == SessionState::MidStream {
                busy_refused
            } else {
                t.vt.has_modal() || has_notice_matching("Review:")
            }
        }
        "/yolo" => {
            t.vt.has_modal()
                || has_notice_matching("permission")
                || has_notice_matching("Permission")
                || has_notice_matching("full-access")
        }
        "/copy" => {
            if matches!(state, SessionState::Empty | SessionState::MidStream) {
                has_notice_matching("Nothing to copy yet")
            } else {
                has_notice_matching("Sent the response (") && has_notice_matching("terminal clipboard")
            }
        }
        "/statusline" | "/permission" => t.vt.has_modal(),
        "/approval" => has_notice_matching("Approval policy: "),
        "/env" => has_notice_matching("No remote environments configured"),
        // every matrix session fits in the replayed window
        "/earlier" => has_notice_matching("Beginning of conversation"),
        _ => false,
    }
}

async fn check_command_outcome(
    cmd: &str,
    state: SessionState,
    snap: &CommandSnapshot,
    t: &mut Term,
) -> Result<(), String> {
    let expected_command_error = matches!((cmd, state), ("/clone", SessionState::Empty | SessionState::AfterResume));
    let cmd_name = cmd.split_whitespace().next().unwrap_or(cmd);
    let err_prefix = format!("{cmd_name}: ");
    if !expected_command_error && t.vt.notice_texts().iter().any(|n| n.starts_with(&err_prefix)) {
        return Err(format!(
            "{cmd} in {} state raised unexpected command error notice ({:?}):\n{}",
            state.label(),
            t.vt.notice_texts(),
            t.screen()
        ));
    }
    if !command_settled(cmd, state, snap, t) {
        return Err(format!(
            "{cmd} in {} state did not produce expected outcome (notices={:?}, modal={}, busy={}):\n{}",
            state.label(),
            t.vt.notice_texts(),
            t.vt.has_modal(),
            t.vt.busy(),
            t.screen()
        ));
    }
    if cmd == "/web" {
        let (handled, ok, msg): (bool, bool, String) = eval(
            &t.vt.host,
            "return LAST_CMD_OUTCOME ~= nil and LAST_CMD_OUTCOME.handled == true, LAST_CMD_OUTCOME ~= nil and LAST_CMD_OUTCOME.ok == true, LAST_CMD_OUTCOME and LAST_CMD_OUTCOME.message or ''",
        )
        .await;
        if !handled
            || !ok
            || !msg.contains("mode: ")
            || !msg.contains("search active: ")
            || !msg.contains("fetch active: ")
        {
            return Err(format!("/web did not report web status (handled={handled}, ok={ok}, msg={msg:?})"));
        }
    }
    if cmd == "/copy"
        && matches!(state, SessionState::AfterTurn | SessionState::AfterCompaction | SessionState::AfterResume)
    {
        let (ok, method, bytes): (bool, String, usize) = eval(
            &t.vt.host,
            "return LAST_COPY_OUTCOME ~= nil and LAST_COPY_OUTCOME.ok == true, LAST_COPY_OUTCOME and LAST_COPY_OUTCOME.method or '', LAST_COPY_OUTCOME and LAST_COPY_OUTCOME.bytes or 0",
        )
        .await;
        let expected_bytes = match state {
            SessionState::AfterTurn => "matrix reply".len(),
            SessionState::AfterCompaction => "compacted turn two".len(),
            SessionState::AfterResume => "resumed reply".len(),
            _ => unreachable!(),
        };
        if !ok || method != "osc52" || bytes != expected_bytes {
            return Err(format!(
                "/copy in {} did not emit expected OSC 52 copy (ok={ok}, method={method:?}, bytes={bytes}, expected_bytes={expected_bytes})",
                state.label()
            ));
        }
    }
    Ok(())
}

async fn check_standard_cell(
    t: &mut Term,
    wait_idle: bool,
    screen_check: impl FnOnce(&mut Term) -> Result<(), String>,
) -> Result<(), String> {
    let screen = t.screen();
    check_no_lua_or_error_chrome(&screen)?;
    screen_check(t)?;
    t.check_invariants()?;
    assert_input_usable(t, wait_idle).await?;
    t.check_invariants()?;
    Ok(())
}

#[tokio::test]
async fn matrix_covers_every_builtin_slash_command() {
    local(async {
        let t = setup_state(SessionState::Empty, &[], json!({})).await;
        expose(&t.vt.host);
        let registered: Vec<String> = eval(
            &t.vt.host,
            r#"
            local out = {}
            local cmds = C.cordis:get("commands")
            for _, d in ipairs(cmds:list().data) do
                if not d.alias_of and string.sub(d.name, 1, 6) ~= "skill:" then
                    out[#out + 1] = d.name
                end
            end
            table.sort(out)
            return out
            "#,
        )
        .await;
        let expected: BTreeSet<&str> = SESSION_RESET_COMMANDS
            .iter()
            .chain(SIDE_COMMANDS.iter())
            .chain(SESSION_HISTORY_COMMANDS.iter())
            .chain(SESSION_MANAGE_COMMANDS.iter())
            .chain(INFO_AND_PICKER_COMMANDS.iter())
            .chain([AGENTS_COMMAND, ARCHIVE_COMMAND, EXIT_COMMAND].iter())
            .map(|cmd| cmd.trim_start_matches('/').split_whitespace().next().unwrap())
            .collect();
        let missing: Vec<&str> =
            registered.iter().map(String::as_str).filter(|name| !expected.contains(name)).collect();
        let extra: Vec<&str> = expected.iter().copied().filter(|name| !registered.iter().any(|r| r == name)).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "built-in slash command mismatch: missing={missing:?} extra={extra:?} (registered: {registered:?})"
        );
    })
    .await
}

#[tokio::test]
async fn matrix_new_and_clear_redraw_welcome_banner_across_states() {
    local(async {
        for cmd in SESSION_RESET_COMMANDS.iter().copied().chain(["/clear"]) {
            for state in SessionState::ALL {
                let mut t = setup_state(state, &[], json!({})).await;
                if state == SessionState::MidStream {
                    run_slash_until(&mut t, cmd, |t| t.vt.has_modal()).await;
                    t.key(KeyCode::Char('y'), Modifiers::NONE);
                    t.step().await;
                    t.until_vt(&format!("{cmd} confirmed reset"), |t| {
                        !t.vt.busy() && !t.vt.has_modal() && invariants::has_welcome_banner(&t.history())
                    })
                    .await;
                } else {
                    run_slash_until(&mut t, cmd, |t| !t.vt.busy() && invariants::has_welcome_banner(&t.history()))
                        .await;
                }
                let res = check_standard_cell(&mut t, true, |t| {
                    let hist = t.history();
                    if !invariants::has_welcome_banner(&hist) {
                        return Err(format!("{cmd} did not redraw welcome banner:\n{hist}"));
                    }
                    Ok(())
                })
                .await;
                assert_matrix_cell(cmd, state, res);
            }
        }
    })
    .await
}

#[tokio::test]
async fn matrix_side_and_btw_across_states() {
    local(async {
        for cmd in SIDE_COMMANDS {
            for state in SessionState::ALL {
                let mut t = setup_state(state, &[json!({ "text": "SIDE_MATRIX_REPLY_91" })], json!({})).await;
                expose(&t.vt.host);
                exec(
                    &t.vt.host,
                    "SIDE_SETTLED = false; C.cordis:on('conversation/settled', function() SIDE_SETTLED = true end)",
                )
                .await;
                let line = format!("{cmd} What is 2+2?");
                t.vt.type_str(&line);
                t.key(KeyCode::Enter, Modifiers::NONE);
                t.step().await;

                // Wait until either the side turn settles after showing its reply or an error notice shows up.
                let mut warning_screen: Option<String> = None;
                let end = Instant::now() + Duration::from_secs(10);
                while Instant::now() < end {
                    t.step().await;
                    let s = t.screen();
                    if warning_screen.is_none() && s.contains("⚠ Warning") {
                        warning_screen = Some(s.clone());
                    }
                    if s.contains("session.no_history")
                        || s.contains("no history")
                        || s.contains("Send a main conversation message")
                    {
                        break;
                    }
                    if s.contains("SIDE_MATRIX_REPLY_91")
                        && eval::<bool>(&t.vt.host, "return SIDE_SETTLED == true").await
                    {
                        t.step().await;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }

                let res = (|| {
                    let s = t.screen();
                    if s.contains("session.no_history")
                        || s.contains("no history")
                        || s.contains("Send a main conversation message")
                    {
                        return Err(format!("{cmd} failed on {} state:\n{s}", state.label()));
                    }
                    if !s.contains("SIDE_MATRIX_REPLY_91") {
                        let shown = warning_screen.as_deref().unwrap_or(&s);
                        return Err(format!("{cmd} never rendered side answer:\n{shown}"));
                    }
                    if s.matches("SIDE_MATRIX_REPLY_91").count() != 1 {
                        return Err(format!(
                            "{cmd} rendered side answer {} times (expected 1):\n{s}",
                            s.matches("SIDE_MATRIX_REPLY_91").count()
                        ));
                    }
                    t.check_invariants()?;
                    Ok(())
                })();

                assert_matrix_cell(cmd, state, res);

                // Cleanly close side conversation and verify the main editor input remains usable.
                t.key(KeyCode::Escape, Modifiers::NONE);
                t.step().await;
                let input_res = assert_input_usable(&mut t, false).await;
                assert_matrix_cell(cmd, state, input_res);
            }
        }
    })
    .await
}

#[tokio::test]
async fn matrix_ctrl_t_transcript_toggle_across_states() {
    local(async {
        for state in SessionState::ALL {
            let mut t = setup_state(state, &[], json!({})).await;
            t.ctrl('t');
            t.until_vt("transcript overlay open", |t| t.vt.transcript_open()).await;
            t.key(KeyCode::Escape, Modifiers::NONE);
            t.until_vt("returned to main screen", |t| !t.vt.transcript_open()).await;
            let res = check_standard_cell(&mut t, false, |t| {
                let obs = invariants::observe_term(t, true);
                invariants::check_no_duplicated_prompt_box(&obs)
            })
            .await;
            assert_matrix_cell("ctrl+t", state, res);
        }
    })
    .await
}

#[tokio::test]
async fn matrix_ctrl_o_expand_toggle_across_states() {
    local(async {
        for state in SessionState::ALL {
            let mut t = setup_state(state, &[], json!({})).await;
            if state != SessionState::Empty {
                // Ensure a committed tool/reasoning block exists so Ctrl+O exercises committed toggle.
                exec(
                    &t.vt.host,
                    r#"
                    local id = mare.ui.push("reasoning", {
                        node = "compact thought summary",
                        expanded = "EXPANDED_THOUGHT_BODY",
                    })
                    mare.ui.finish(id)
                    "#,
                )
                .await;
                t.until("reasoning committed", |s| s.contains("compact thought summary")).await;
            }
            // First Ctrl+O: expand
            t.ctrl('o');
            t.step().await;
            // Second Ctrl+O: return to compact view
            t.ctrl('o');
            t.step().await;

            let res = check_standard_cell(&mut t, false, |t| {
                if state != SessionState::Empty {
                    if t.vt.transcript_open() {
                        return Err(format!("second Ctrl+O left transcript overlay open:\n{}", t.screen()));
                    }
                    if t.vt.expand_all() {
                        return Err(format!("second Ctrl+O left expand_all=true:\n{}", t.screen()));
                    }
                    if t.history().contains("EXPANDED_THOUGHT_BODY") {
                        return Err(format!("second Ctrl+O did not re-collapse committed block:\n{}", t.history()));
                    }
                }
                Ok(())
            })
            .await;
            assert_matrix_cell("ctrl+o", state, res);
        }
    })
    .await
}

#[tokio::test]
async fn matrix_edit_write_patch_diffs_collapse_in_compact_view() {
    local(async {
        let big_body: String = (1..=120).map(|i| format!("line_{i:03} = true\n")).collect();
        let overwritten_body: String = (1..=120).map(|i| format!("rewritten_{i:03} = false\n")).collect();
        let old_block: String = (1..=80).map(|i| format!("rewritten_{i:03} = false\n")).collect();
        let new_block: String = (1..=80).map(|i| format!("edited_{i:03} = false\n")).collect();
        let mut patch = String::from("*** Begin Patch\n*** Update File: big.txt\n@@\n");
        for i in 1..=80 {
            let _ = writeln!(patch, "-line_{i:03} = true");
        }
        for i in 1..=80 {
            let _ = writeln!(patch, "+patched_{i:03} = 1");
        }
        patch.push_str("*** End Patch\n");

        let mk_cfg = |edit_mode: &str| {
            json!({
                "logo": false,
                "plugins": {
                    "tools": { "edit_mode": edit_mode },
                    "permissions": { "enabled": true, "preset": "full-access", "untrusted_preset": "full-access" },
                    "onboarding": { "plugins": false, "extras": false }
                }
            })
        };

        // 1. Replace mode: write (new + overwrite) and edit diffs collapse in compact view.
        {
            let mut t = Term::with_all_builtins(
                json!([
                    { "tool_calls": [{ "name": "write", "arguments": { "path": "big.txt", "content": big_body } }] },
                    { "text": "wrote big file" },
                    { "tool_calls": [{ "name": "write", "arguments": { "path": "big.txt", "content": overwritten_body } }] },
                    { "text": "rewrote big file" },
                    { "tool_calls": [{ "name": "edit", "arguments": { "path": "big.txt", "old_string": old_block, "new_string": new_block } }] },
                    { "text": "edited big file" }
                ]),
                mk_cfg("replace"),
                json!({}),
                100,
                30,
                |_| {},
            )
            .await;

            t.submit("write big.txt").await;
            t.idle().await;
            let res = check_standard_cell(&mut t, true, |t| {
                let hist = t.history();
                if !hist.contains("wrote big file") || !hist.contains("Wrote big.txt") {
                    return Err(format!("new-file write did not render summary:\n{hist}"));
                }
                if hist.contains("line_070 = true") {
                    return Err(format!("new-file write dumped full content:\n{hist}"));
                }
                Ok(())
            })
            .await;
            assert_matrix_cell("diff_collapse_write_new", SessionState::AfterTurn, res);

            for (prompt, done_marker, needle) in [
                ("rewrite big.txt", "rewrote big file", "rewritten_070 = false"),
                ("edit big.txt", "edited big file", "edited_070 = false"),
            ] {
                t.submit(prompt).await;
                t.idle().await;
                let res = check_standard_cell(&mut t, true, |t| {
                    let hist = t.history();
                    if !hist.contains(done_marker) || !hist.contains("big.txt") {
                        return Err(format!("{prompt} did not render tool header + reply:\n{hist}"));
                    }
                    if hist.contains(needle) || !hist.contains("more line") {
                        return Err(format!("diff ({prompt}) did not collapse in compact view:\n{hist}"));
                    }
                    Ok(())
                })
                .await;
                assert_matrix_cell("diff_collapse_replace", SessionState::AfterTurn, res);
            }
        }

        // 2. apply_patch mode: apply_patch diff in compact view.
        {
            let mut t = Term::with_all_builtins(
                json!([
                    { "tool_calls": [{ "name": "write", "arguments": { "path": "big.txt", "content": big_body } }] },
                    { "text": "wrote big file" },
                    { "tool_calls": [{ "name": "apply_patch", "arguments": { "input": patch } }] },
                    { "text": "patched big file" }
                ]),
                mk_cfg("apply_patch"),
                json!({}),
                100,
                30,
                |_| {},
            )
            .await;
            t.submit("write big.txt").await;
            t.idle().await;
            t.submit("patch big.txt").await;
            t.idle().await;
            let res = check_standard_cell(&mut t, true, |t| {
                let hist = t.history();
                if !hist.contains("patched big file") || !hist.contains("big.txt") {
                    return Err(format!("apply_patch did not render tool header + reply:\n{hist}"));
                }
                if hist.contains("patched_070 = 1") || !hist.contains("more line") {
                    return Err(format!("apply_patch diff did not collapse in compact view:\n{hist}"));
                }
                Ok(())
            })
            .await;
            assert_matrix_cell("diff_collapse_apply_patch", SessionState::AfterTurn, res);
        }
    })
    .await
}

#[tokio::test]
async fn matrix_retry_notice_delay_and_border() {
    local(async {
        let mut t = Term::with_all_builtins(
            json!([
                { "error": "stream ended before response.completed from upstream provider edge", "retryable": true },
                { "text": "recovered answer" }
            ]),
            json!({ "logo": false, "plugins": { "llm": { "retry_base_ms": 440 }, "onboarding": { "plugins": false, "extras": false } } }),
            json!({}),
            110,
            24,
            |_| {},
        )
        .await;
        t.submit("hello").await;
        t.until("retry notice", |s| s.contains("Retrying")).await;
        let saw_zero_sec = t.screen().contains("in 0s");
        let border_err = t.check_invariants().err();
        t.idle().await;
        let res = (|| {
            if saw_zero_sec {
                return Err("retry notice displayed `in 0s`".to_string());
            }
            if let Some(e) = border_err {
                return Err(e);
            }
            if t.history().matches("recovered answer").count() != 1 {
                return Err(format!("expected recovered answer once:\n{}", t.history()));
            }
            Ok(())
        })();
        assert_matrix_cell("retry_notice", SessionState::MidStream, res);
    })
    .await
}

#[tokio::test]
async fn matrix_shift_tab_across_states() {
    local(async {
        for state in SessionState::ALL {
            let mut t = setup_state(state, &[], json!({})).await;
            let before_badge = permission_badge(&t.screen());
            t.key(KeyCode::BackTab, Modifiers::SHIFT);
            t.until_vt("shift+tab opened permission picker or changed mode", |t| {
                t.vt.has_modal() || permission_badge(&t.screen()) != before_badge
            })
            .await;
            let res = check_standard_cell(&mut t, false, |t| {
                if !t.vt.has_modal() && permission_badge(&t.screen()) == before_badge {
                    return Err(format!(
                        "shift+tab in {} state neither opened permission picker nor changed mode ({before_badge:?}):\n{}",
                        state.label(),
                        t.screen()
                    ));
                }
                Ok(())
            })
            .await;
            assert_matrix_cell("shift+tab", state, res);
        }
    })
    .await
}

#[tokio::test]
async fn matrix_subagent_spawn_across_states() {
    local(async {
        let perms = json!({
            "agents": { "max_depth": 1 },
            "plugins": {
                "permissions": { "enabled": true, "preset": "full-access", "untrusted_preset": "full-access" }
            }
        });
        for state in SessionState::ALL {
            let mut t = if state == SessionState::MidStream {
                let mut t = Term::with_all_builtins(
                    json!([
                        { "tool_calls": [{ "name": "subagent", "arguments": { "prompt": "child work", "name": "matrix-worker", "wait": false } }] },
                        { "text": "stream chunk alpha\n\nstream chunk beta\n\nstream chunk gamma\n\nSTREAM_DONE", "delay_ms": 80 }
                    ]),
                    json!({
                        "logo": true,
                        "agents": { "max_depth": 1 },
                        "plugins": {
                            "permissions": { "enabled": true, "preset": "full-access", "untrusted_preset": "full-access" },
                            "onboarding": { "plugins": false, "extras": false }
                        }
                    }),
                    json!({}),
                    100,
                    30,
                    |_| {},
                )
                .await;
                t.until_vt("startup settled", |t| !t.vt.starting()).await;
                t.vt.dismiss_notices();
                t.step().await;
                t.submit("spawn while streaming").await;
                t.until_vt("stream started", |t| {
                    t.vt.busy() && t.vt.live_source().contains("stream chunk alpha")
                })
                .await;
                t
            } else {
                let mut t = setup_state(
                    state,
                    &[
                        json!({ "tool_calls": [{ "name": "subagent", "arguments": { "prompt": "child work", "name": "matrix-worker", "wait": true } }] }),
                        json!({ "text": "parent done" }),
                    ],
                    perms.clone(),
                )
                .await;
                t.submit("spawn worker").await;
                t.idle().await;
                t
            };
            run_slash_until(&mut t, AGENTS_COMMAND, |t| t.vt.has_modal() && t.screen().contains("matrix-worker")).await;
            let res = check_standard_cell(&mut t, state != SessionState::MidStream, |t| {
                if !t.screen().contains("matrix-worker") {
                    return Err(format!("expected spawned subagent in /agents:\n{}", t.screen()));
                }
                Ok(())
            })
            .await;
            assert_matrix_cell("subagent_spawn", state, res);
        }
    })
    .await
}

async fn run_session_commands_for_state(cmds: &[&str], state: SessionState) {
    for cmd in cmds {
        let extra =
            if *cmd == "/init" || *cmd == "/retry" { vec![json!({ "text": "followup reply" })] } else { vec![] };
        let mut t = setup_state(state, &extra, json!({})).await;
        let snap = CommandSnapshot::capture(&mut t);
        run_slash_until(&mut t, cmd, |t| command_settled(cmd, state, &snap, t)).await;
        let outcome = check_command_outcome(cmd, state, &snap, &mut t).await;
        let wait_idle = state != SessionState::MidStream;
        let res = check_standard_cell(&mut t, wait_idle, |_| outcome).await;
        assert_matrix_cell(cmd, state, res);
    }
}

#[tokio::test]
async fn matrix_session_history_commands_empty() {
    local(run_session_commands_for_state(SESSION_HISTORY_COMMANDS, SessionState::Empty)).await;
}

#[tokio::test]
async fn matrix_session_manage_commands_empty() {
    local(run_session_commands_for_state(SESSION_MANAGE_COMMANDS, SessionState::Empty)).await;
}

#[tokio::test]
async fn matrix_session_history_commands_after_turn() {
    local(run_session_commands_for_state(SESSION_HISTORY_COMMANDS, SessionState::AfterTurn)).await;
}

#[tokio::test]
async fn matrix_session_manage_commands_after_turn() {
    local(run_session_commands_for_state(SESSION_MANAGE_COMMANDS, SessionState::AfterTurn)).await;
}

#[tokio::test]
async fn matrix_session_history_commands_mid_stream() {
    local(run_session_commands_for_state(SESSION_HISTORY_COMMANDS, SessionState::MidStream)).await;
}

#[tokio::test]
async fn matrix_session_manage_commands_mid_stream() {
    local(run_session_commands_for_state(SESSION_MANAGE_COMMANDS, SessionState::MidStream)).await;
}

#[tokio::test]
async fn matrix_session_history_commands_after_compaction() {
    local(run_session_commands_for_state(SESSION_HISTORY_COMMANDS, SessionState::AfterCompaction)).await;
}

#[tokio::test]
async fn matrix_session_manage_commands_after_compaction() {
    local(run_session_commands_for_state(SESSION_MANAGE_COMMANDS, SessionState::AfterCompaction)).await;
}

#[tokio::test]
async fn matrix_session_history_commands_after_resume() {
    local(run_session_commands_for_state(SESSION_HISTORY_COMMANDS, SessionState::AfterResume)).await;
}

#[tokio::test]
async fn matrix_session_manage_commands_after_resume() {
    local(run_session_commands_for_state(SESSION_MANAGE_COMMANDS, SessionState::AfterResume)).await;
}

#[tokio::test]
async fn matrix_archive_across_states() {
    local(async {
        for state in SessionState::ALL {
            let mut t = setup_state(state, &[], json!({})).await;
            run_slash_until(&mut t, ARCHIVE_COMMAND, |t| {
                !t.vt.busy()
                    && (!matches!(
                        state,
                        SessionState::AfterTurn | SessionState::AfterCompaction | SessionState::AfterResume
                    ) || invariants::has_welcome_banner(&t.history()))
            })
            .await;
            let res = check_standard_cell(&mut t, true, |t| {
                // Only saved sessions (AfterTurn / AfterCompaction / AfterResume) clear & start new.
                if matches!(state, SessionState::AfterTurn | SessionState::AfterCompaction | SessionState::AfterResume)
                    && !invariants::has_welcome_banner(&t.history())
                {
                    return Err(format!("{ARCHIVE_COMMAND} did not redraw welcome banner:\n{}", t.history()));
                }
                Ok(())
            })
            .await;
            assert_matrix_cell(ARCHIVE_COMMAND, state, res);
        }
    })
    .await
}

#[tokio::test]
async fn matrix_exit_across_states() {
    local(async {
        for state in SessionState::ALL {
            let mut t = setup_state(state, &[], json!({})).await;
            run_slash_until(&mut t, EXIT_COMMAND, |t| t.vt.quit_requested()).await;
            let res = (|| {
                if !t.vt.quit_requested() {
                    return Err(format!(
                        "{EXIT_COMMAND} did not request quit in {} state:\n{}",
                        state.label(),
                        t.screen()
                    ));
                }
                t.check_invariants()?;
                Ok(())
            })();
            assert_matrix_cell(EXIT_COMMAND, state, res);
        }
    })
    .await
}

#[tokio::test]
async fn matrix_info_and_picker_slash_commands_across_states() {
    local(async {
        for state in SessionState::ALL {
            let mut t = setup_state(state, &[], json!({})).await;
            for cmd in INFO_AND_PICKER_COMMANDS {
                if state == SessionState::MidStream && !t.vt.busy() {
                    // Restart a MidStream turn if an earlier command ran long enough for the stream to end.
                    drop(t);
                    t = setup_state(state, &[], json!({})).await;
                }
                let mut snap = CommandSnapshot::capture(&mut t);
                for attempt in 0..5 {
                    let ended = |t: &mut Term| state == SessionState::MidStream && !t.vt.busy();
                    run_slash_until(&mut t, cmd, |t| ended(t) || command_settled(cmd, state, &snap, t)).await;
                    if !ended(&mut t) {
                        break;
                    }
                    assert!(attempt < 4, "{cmd} mid-stream turn ended before command settled across 5 attempts");
                    drop(t);
                    t = setup_state(state, &[], json!({})).await;
                    snap = CommandSnapshot::capture(&mut t);
                }
                let outcome = check_command_outcome(cmd, state, &snap, &mut t).await;
                let res = check_standard_cell(&mut t, false, |_| outcome).await;
                assert_matrix_cell(cmd, state, res);
                t.vt.dismiss_notices();
                t.step().await;
            }
        }
    })
    .await
}
