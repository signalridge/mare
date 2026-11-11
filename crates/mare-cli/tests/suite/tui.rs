//! SPEC §8 TUI e2e, main layer: the real app in-process (`mare_cli::testkit`), its frames fed into
//! a virtual terminal (vt100; Codex `tui/src/test_backend.rs` VT100Backend, pi
//! `packages/tui/test/virtual-terminal.ts`). Offline model (`provider-faux`); assertions and
//! snapshots are on screen text, never raw bytes.

use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use mare_cli::testkit::Vt;
use mare_shared::ui::Mode;
use mare_tui::tty::{KeyCode, KeyEvent, Modifiers};
use serde_json::{Value, json};

use crate::common::*;

/// Ceiling of every wait on the app (a condition poll, not a sleep): generous so a loaded
/// machine finishes first, and a real hang still fails with the screen in the message.
const WAIT: Duration = Duration::from_secs(60);

/// The app plus a virtual terminal with scrollback.
struct Term {
    vt: Vt,
    parser: vt100::Parser,
    /// turns ended before the last submit
    ended: usize,
    _env: TestEnv,
}

impl Term {
    async fn new(script: Value, w: u16, h: u16) -> Self {
        Self::with(script, json!({}), w, h).await
    }

    async fn with(script: Value, config: Value, w: u16, h: u16) -> Self {
        Self::build(script, config, json!({}), w, h, |_| {}).await
    }

    /// `prepare` runs on the workspace before the host starts (e.g. project resources).
    async fn build(script: Value, config: Value, args: Value, w: u16, h: u16, prepare: impl FnOnce(&TestEnv)) -> Self {
        let env = TestEnv::new().await;
        prepare(&env);
        // the logo and the welcome line (with the temp cwd) have their own render tests; the
        // permissions plugin on, as in normal use
        let mut b = env
            .host()
            .faux(script)
            .config(json!({ "logo": false, "plugins": { "permissions": { "enabled": true } } }))
            .config(config)
            .args(args);
        b.opts.mode = Mode::Tui;
        let vt = Vt::new(b.opts, w, h).await.unwrap();
        let mut t = Self { vt, parser: vt100::Parser::new(nz(h), nz(w), 2000), ended: 0, _env: env };
        t.step().await;
        t
    }

    /// One frame: run what's queued, draw, feed the bytes to the virtual terminal.
    async fn step(&mut self) {
        self.vt.frame().await;
        let out = self.vt.output();
        self.parser.process(&out);
    }

    /// Draw frames until `f(screen)` holds (polling with a deadline; no fixed sleeps).
    async fn until(&mut self, what: &str, f: impl Fn(&str) -> bool) {
        let end = Instant::now() + WAIT;
        loop {
            self.step().await;
            if f(&self.screen()) {
                return;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}; screen:\n{}", self.screen());
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    fn screen(&self) -> String {
        self.parser.screen().contents()
    }

    /// Everything the terminal holds: scrollback (oldest first) and the visible screen.
    fn history(&mut self) -> String {
        let rows = self.parser.screen().size().0.get() as usize;
        self.parser.screen_mut().set_scrollback(usize::MAX);
        let max = self.parser.screen().scrollback();
        let mut out = String::new();
        let mut off = max;
        loop {
            self.parser.screen_mut().set_scrollback(off);
            let c = self.parser.screen().contents();
            // at offset `off` the top `off.min(rows)` rows come from scrollback
            let take = if off == 0 { rows } else { off.min(rows) };
            for l in c.lines().take(take) {
                out.push_str(l);
                out.push('\n');
            }
            if off == 0 {
                break;
            }
            off = off.saturating_sub(rows);
        }
        self.parser.screen_mut().set_scrollback(0);
        out
    }

    fn key(&mut self, code: KeyCode, m: Modifiers) {
        self.vt.key(KeyEvent::new(code, m));
    }

    /// Type `text`, press Enter, and remember how many turns had ended (for [`Self::idle`]).
    async fn submit(&mut self, text: &str) {
        self.ended = self.vt.turns_ended();
        self.vt.type_str(text);
        self.key(KeyCode::Enter, Modifiers::NONE);
        self.step().await;
    }

    async fn resize(&mut self, w: u16, h: u16) {
        self.parser.screen_mut().set_size(nz(h), nz(w));
        self.vt.resize(w, h);
        self.step().await;
    }

    /// Wait until the turn started by the last [`Self::submit`] has ended, then draw.
    async fn idle(&mut self) {
        let end = Instant::now() + WAIT;
        loop {
            self.step().await;
            if self.vt.turns_ended() > self.ended && !self.vt.busy() {
                self.step().await;
                return;
            }
            assert!(Instant::now() < end, "turn never ended; screen:\n{}", self.screen());
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }
}

fn nz(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).expect("non-zero terminal size")
}

impl Term {
    /// Screen text for a snapshot: notices dropped, redrawn, trailing blank lines trimmed.
    async fn snap(&mut self) -> String {
        self.vt.dismiss_notices();
        self.step().await;
        trimmed(&self.screen())
    }
}

/// Screen text without trailing blank lines, temp paths masked (stable snapshots).
fn trimmed(s: &str) -> String {
    let lines: Vec<String> = s.lines().map(|l| mask_turn_end(&mask_tmp(l.trim_end()))).collect();
    let end = lines.iter().rposition(|l| !l.is_empty()).map(|i| i + 1).unwrap_or(0);
    lines[..end].join("\n")
}

/// The closing line of a turn ("worked 4s · 28 tokens · 02:46"): duration and clock masked.
fn mask_turn_end(l: &str) -> String {
    let lead = l.len() - l.trim_start().len();
    let body = &l[lead..];
    let Some(rest) = body.strip_prefix("worked ").or_else(|| body.strip_prefix("interrupted after ")) else {
        return l.to_string();
    };
    let verb = &body[..body.len() - rest.len()];
    let mut parts: Vec<String> = rest.split(" · ").map(str::to_string).collect();
    parts[0] = "Ns".into();
    if let Some(last) = parts.last_mut()
        && last.len() == 5
        && last.as_bytes()[2] == b':'
    {
        *last = "HH:MM".into();
    }
    format!("{}{verb}{}", &l[..lead], parts.join(" · "))
}

/// A Windows temp path (`C:\Users\…\Temp\.tmpX`, `~\AppData\Local\Temp\.tmpX`, shortened
/// `…\Temp\.tmpX`), the whole token, as `/tmp/x`: [`mask_tmp`] then masks it like a Unix one.
fn win_tmp_as_unix(l: &str) -> String {
    let mut out = String::new();
    let mut rest = l;
    // a temp dir's own name (`\.tmpX`), or a path cut off by a title's width before it reaches
    // that name (`C:\Users\…\AppData\…`, `~\AppData\…`)
    let next = |r: &str| ["\\.tmp", "C:\\Users\\", "~\\AppData\\"].iter().filter_map(|p| r.find(p)).min();
    while let Some(i) = next(rest) {
        let start =
            rest[..i].rfind([' ', '│']).map(|j| j + rest[j..].chars().next().map_or(1, char::len_utf8)).unwrap_or(0);
        let end = rest[i..].find([' ', '│']).map_or(rest.len(), |e| i + e);
        out.push_str(&rest[..start]);
        out.push_str("/tmp/x");
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// `/private/var/folders/…`, `/var/folders/…`, `/tmp/…` (possibly truncated with `…`) → `<tmp>`,
/// and the padding / title-border fill after it collapsed (temp paths differ per platform).
fn mask_tmp(l: &str) -> String {
    let l = &win_tmp_as_unix(l);
    let mut out = String::new();
    let mut rest = l.as_str();
    // a temp path shortened by `display_path` ("…/T/.tmpAbC123", "…/folders/k4/…/.tmpX")
    while let Some(i) = ["…/T/.tmp", "…/folders/", "…/tmp/"].iter().filter_map(|p| rest.find(p)).min() {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let end = tail.find([' ', '│']).unwrap_or(tail.len());
        out.push_str("<tmp>");
        rest = tail[end..].trim_start_matches(' ');
        if end < tail.len() && tail[end..].starts_with(' ') {
            out.push(' ');
        }
    }
    let shortened = std::mem::take(&mut out) + rest;
    let mut rest = shortened.as_str();
    while let Some(i) = ["/private/var/folders/", "/var/folders/", "/tmp/"].iter().filter_map(|p| rest.find(p)).min() {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let end = tail.find([' ', '│', '…']).unwrap_or(tail.len());
        out.push_str("<tmp>");
        rest = &tail[end..];
        if let Some(r) = rest.strip_prefix('…') {
            rest = r;
        }
        // temp paths differ in length per platform: the padding after them too
        let trimmed = rest.trim_start_matches(' ');
        if trimmed.len() != rest.len() {
            out.push(' ');
            rest = trimmed;
        }
        // …and the border fill after a path in a box title
        let trimmed = rest.trim_start_matches('─');
        if trimmed.len() != rest.len() {
            out.push('─');
            rest = trimmed;
        }
    }
    out.push_str(rest);
    out
}

#[tokio::test]
async fn typing_shows_in_the_input_box_and_submit_streams_the_answer() {
    local(async {
        let mut t = Term::new(json!([{ "text": "Hello from the model." }]), 60, 16).await;
        t.vt.type_str("hi there");
        t.until("the typed text", |s| s.contains("hi there")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        t.until("the answer", |s| s.contains("Hello from the model.")).await;
        assert_eq!(t.vt.editor_text(), "", "the input box is cleared after submit");
        // the prompt and the answer are in the transcript, the input box stays at the bottom
        let screen = t.screen();
        assert!(screen.contains("hi there"), "{screen}");
        let last = trimmed(&screen).lines().count();
        assert!(last >= 3, "{screen}");
    })
    .await
}

#[tokio::test]
async fn an_overflowing_answer_commits_to_scrollback_once_and_keeps_the_input_box() {
    local(async {
        let body: String = (1..=40).map(|i| format!("line {i:02}\n\n")).collect();
        let mut t = Term::new(json!([{ "text": body }]), 50, 12).await;
        t.submit("long please").await;
        t.idle().await;
        let hist = t.history();
        for i in [1, 20, 40] {
            let needle = format!("line {i:02}");
            assert_eq!(hist.matches(&needle).count(), 1, "{needle} committed exactly once:\n{hist}");
        }
        // the earliest lines left the screen; the input box is still drawn at the bottom
        let screen = t.screen();
        assert!(!screen.contains("line 01"), "{screen}");
        assert!(screen.contains('╰'), "input box at the bottom:\n{screen}");
        insta::assert_snapshot!("overflow_screen", t.snap().await);
    })
    .await
}

#[tokio::test]
async fn resizing_rewraps_history_and_a_resize_mid_stream_loses_nothing() {
    local(async {
        let para = "alpha bravo charlie delta echo foxtrot golf hotel india juliett kilo lima mike \
                    november oscar papa quebec romeo sierra tango uniform victor whiskey xray yankee zulu";
        let slow = format!("{para} END-OF-STREAM");
        let mut t = Term::new(json!([{ "text": para }, { "text": slow, "delay_ms": 5 }]), 90, 20).await;
        t.submit("first").await;
        t.idle().await;
        t.resize(40, 20).await;
        let screen = t.screen();
        assert!(screen.lines().all(|l| l.trim_end().chars().count() <= 40), "rewrapped to 40:\n{screen}");
        assert!(screen.contains("zulu"), "{screen}");
        // resize while the second answer streams: it ends once, complete
        t.submit("second").await;
        // count in scrollback and screen: a first-run notice card (Windows) can push the first
        // answer off the screen
        t.until_vt("streaming to start", |t| format!("{}{}", t.history(), t.screen()).matches("alpha").count() >= 2)
            .await;
        t.resize(70, 20).await;
        t.idle().await;
        let hist = t.history();
        assert_eq!(hist.matches("END-OF-STREAM").count(), 1, "{hist}");
        insta::assert_snapshot!("after_resize_mid_stream", t.snap().await);
    })
    .await
}

#[tokio::test]
async fn bracketed_and_large_pastes_land_in_the_input_box() {
    local(async {
        let mut t = Term::new(json!([]), 60, 14).await;
        t.vt.paste("short paste");
        t.until("the small paste", |s| s.contains("short paste")).await;
        assert_eq!(t.vt.editor_text(), "short paste");
        let big: String = (0..30).map(|i| format!("row {i}\n")).collect();
        t.vt.paste(&big);
        t.until("the folded paste", |s| s.contains("[Pasted text #1 +")).await;
        assert!(!t.screen().contains("row 29"), "a large paste is folded, not drawn:\n{}", t.screen());
    })
    .await
}

#[tokio::test]
async fn wide_characters_and_emoji_take_two_columns() {
    local(async {
        // multi-byte characters stream across chunk boundaries (faux cuts ~8-byte chunks)
        let mut t = Term::new(json!([{ "text": "中文😀ok 中文😀ok" }]), 50, 24).await;
        t.submit("w").await;
        t.idle().await;
        t.until("the answer", |s| s.contains("中文")).await;
        let screen = t.parser.screen();
        let (rows, cols) = (screen.size().0.get(), screen.size().1.get());
        let mut found = false;
        for r in 0..rows {
            for c in 0..cols {
                if screen.cell(r, c).is_some_and(|x| x.contents() == "中") {
                    found = true;
                    let at = |dc: u16| screen.cell(r, c + dc).map(|x| x.contents().to_string()).unwrap_or_default();
                    assert!(screen.cell(r, c).unwrap().is_wide(), "中 is wide");
                    assert_eq!(at(2), "文", "文 starts two columns later");
                    assert_eq!(at(4), "😀", "the emoji starts after two wide characters");
                    assert_eq!(at(6), "o", "the emoji takes two columns");
                }
            }
        }
        assert!(found, "{}", t.screen());
    })
    .await
}

#[tokio::test]
async fn markdown_answers_render_with_the_styled_elements() {
    local(async {
        let md = "# Title\n\nSome `code` here.\n\n- one\n  - nested\n\n```rust\nfn main() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n> quoted";
        let mut t = Term::new(json!([{ "text": md }]), 60, 30).await;
        t.submit("md").await;
        t.idle().await;
        let screen = t.screen();
        assert!(screen.contains("Title") && !screen.contains("# Title"), "headings without #:\n{screen}");
        assert!(screen.contains("rust"), "code card language label:\n{screen}");
        assert!(screen.contains('▎'), "quote bar:\n{screen}");
        insta::assert_snapshot!("markdown_answer", t.snap().await);
    })
    .await
}

#[tokio::test]
async fn the_transcript_overlay_opens_searches_and_closes() {
    local(async {
        let mut t = Term::new(json!([{ "text": "needle in the haystack" }]), 60, 14).await;
        t.submit("find it").await;
        t.idle().await;
        t.key(KeyCode::Char('t'), Modifiers::CONTROL);
        t.until("the transcript", |s| s.contains("needle in the haystack") && s.contains("find it")).await;
        // `/` search inside the overlay
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.vt.type_str("needle");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("a match count", |s| s.contains("/needle  1 of")).await;
        insta::assert_snapshot!("transcript_search", t.snap().await);
        // Esc clears the search, a second Esc closes the overlay
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the main screen", |s| s.contains('╰')).await;
    })
    .await
}

#[tokio::test]
async fn the_key_menu_lists_keys() {
    local(async {
        let mut t = Term::new(json!([]), 70, 24).await;
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("the key menu", |s| s.contains("─ Keys ─") && s.contains(" of ")).await;
        insta::assert_snapshot!("key_menu", t.snap().await);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the menu to close", |s| !s.contains("─ Keys ─")).await;
    })
    .await
}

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
        assert!(messages.contains("declined by the user: use the scratch dir"), "{messages}");
    })
    .await
}

/// The approval keys (Codex approval_overlay.rs): `y` allows once, `a` for the session —
/// whichever item is highlighted.
#[tokio::test]
async fn approval_keys_answer_without_moving_the_selection() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "A" } }] },
            { "text": "wrote a" },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "b.txt", "content": "B" } }] },
            { "text": "wrote b" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut t = Term::with(script, cfg, 80, 24).await;
        let cwd = t._env.cwd.clone();
        t.submit("write a").await;
        t.until("the dialog", |s| s.contains("Allow once")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Down, Modifiers::NONE); // on "Deny": the key still decides
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.idle().await;
        assert!(cwd.join("a.txt").exists(), "y allowed it");
        t.submit("write b").await;
        t.until("the second dialog", |s| s.contains("Allow once")).await;
        t.key(KeyCode::Char('a'), Modifiers::NONE);
        t.idle().await;
        assert!(cwd.join("b.txt").exists(), "a allowed it (for the session)");
    })
    .await
}

/// A notification card never covers a popup (the startup "Permissions" toast hid the approval
/// dialog's preview pane) and never grows the live area for it: with a dialog open it shows only
/// in rows already above the dialog, else it waits and shows once the dialog closes.
#[tokio::test]
async fn notification_cards_stay_clear_of_an_open_dialog() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "PREVIEW-LINE" } }] },
            { "text": "wrote a" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut t = Term::with(script, cfg, 100, 30).await;
        t.submit("write a").await;
        t.until("the dialog", |s| s.contains("Allow once") && s.contains("PREVIEW-LINE")).await;
        let before = t.screen();
        exec(&t.vt.host, "mare.ui.notify('TOAST-MARK a notice while the dialog is open', 'info')").await;
        for _ in 0..5 {
            t.step().await;
        }
        let screen = t.screen();
        let rows: Vec<&str> = screen.lines().collect();
        let allow = rows.iter().position(|l| l.contains("Allow once")).unwrap();
        let top =
            (0..allow).rev().find(|&i| rows[i].trim_start().starts_with('╭') && !rows[i].starts_with("    ")).unwrap();
        assert!(rows[top..].iter().all(|l| !l.contains("TOAST-MARK")), "no card over the dialog:\n{screen}");
        assert!(screen.contains("PREVIEW-LINE") && screen.contains("Deny and stop"), "{screen}");
        let at = |s: &str| s.lines().position(|l| l.contains("Allow once"));
        assert_eq!(at(&screen), at(&before), "the dialog didn't move:\n{before}\n---\n{screen}");
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.idle().await;
        t.until("the card, once the dialog is gone", |s| s.contains("TOAST-MARK")).await;
    })
    .await
}

#[tokio::test]
async fn the_tree_overlay_lists_the_conversation() {
    local(async {
        let mut t = Term::new(json!([{ "text": "first answer" }, { "text": "second answer" }]), 80, 24).await;
        t.submit("question one").await;
        t.idle().await;
        t.submit("question two").await;
        t.idle().await;
        t.submit("/tree").await;
        t.until("the tree overlay", |s| s.contains("question one") && s.contains("question two") && s.contains('╭'))
            .await;
        insta::assert_snapshot!("tree_overlay", t.snap().await);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the overlay to close", |s| s.contains("Ask mare")).await;
    })
    .await
}

/// SE bug 2: Esc Esc rewinds only with an empty input (Codex app_backtrack.rs:150); with a
/// draft it does nothing, and a rewind never puts the old prompt over a draft. SPEC §6.8.1 row 1:
/// it opens the /undo picker (newest prompt first) instead of rewinding one prompt at once.
#[tokio::test]
async fn double_esc_never_overwrites_a_draft() {
    local(async {
        let mut t = Term::new(json!([{ "text": "first answer" }, { "text": "second answer" }]), 80, 24).await;
        t.submit("question one").await;
        t.idle().await;
        t.submit("question two").await;
        t.idle().await;
        t.vt.type_str("my draft");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Escape, Modifiers::NONE);
        for _ in 0..5 {
            t.step().await;
        }
        assert_eq!(t.vt.editor_text(), "my draft", "a draft is never replaced");
        // emptied, Esc Esc rewinds: the last prompt comes back to the input
        t.key(KeyCode::Char('c'), Modifiers::CONTROL);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the rewind picker", |s| s.contains("Rewind the conversation") && s.contains("question one")).await;
        assert_eq!(t.vt.editor_text(), "", "the picker rewinds nothing by itself");
        t.key(KeyCode::Enter, Modifiers::NONE);
        let end = Instant::now() + WAIT;
        while t.vt.editor_text() != "question two" {
            assert!(Instant::now() < end, "no rewind; input: {:?}", t.vt.editor_text());
            t.step().await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
}

/// Day headings in the /resume picker are shown but never selected: the cursor starts on the
/// first session and moving skips them; Enter resumes.
#[tokio::test]
async fn resume_picker_headings_are_never_selected() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        let dir = t._env.home.path().join("state/sessions").join(mare_store::cwd_slug(&t._env.cwd));
        std::fs::create_dir_all(&dir).unwrap();
        for (file, id, text) in [
            ("2026-01-01T00-00-00_aaa.jsonl", "sa", "refactor the parser"),
            ("2026-01-02T00-00-00_bbb.jsonl", "sb", "fix the flaky test"),
        ] {
            let lines = [
                json!({ "type": "session", "version": 2, "id": id, "cwd": t._env.cwd }),
                json!({ "type": "message", "id": format!("{id}-1"), "parent": null,
                    "message": { "role": "user", "content": [{ "type": "text", "text": text }] } }),
            ];
            std::fs::write(dir.join(file), lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        }
        t.submit("/resume").await;
        t.until("the picker on the first session", |s| s.contains("2 of 3")).await;
        t.key(KeyCode::Up, Modifiers::NONE);
        t.until("wrapped past the heading", |s| s.contains("3 of 3")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("over the heading again", |s| s.contains("2 of 3")).await;
        t.key(KeyCode::Char('k'), Modifiers::NONE);
        t.until("k stops at the first session", |s| s.contains("2 of 3")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("resumed", |s| !s.contains(" of 3") && s.contains("Ask mare")).await;
    })
    .await
}

#[tokio::test]
async fn resume_lists_sessions_and_filters_by_text() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        // two earlier sessions of this workspace, with distinct ids
        let dir = t._env.home.path().join("state/sessions").join(mare_store::cwd_slug(&t._env.cwd));
        std::fs::create_dir_all(&dir).unwrap();
        for (file, id, text) in [
            ("2026-01-01T00-00-00_aaa.jsonl", "sa", "refactor the parser"),
            ("2026-01-02T00-00-00_bbb.jsonl", "sb", "fix the flaky test"),
        ] {
            let lines = [
                json!({ "type": "session", "version": 2, "id": id, "cwd": t._env.cwd }),
                json!({ "type": "message", "id": format!("{id}-1"), "parent": null,
                    "message": { "role": "user", "content": [{ "type": "text", "text": text }] } }),
            ];
            let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
            std::fs::write(dir.join(file), body).unwrap();
        }
        t.submit("/resume").await;
        t.until("the resume picker", |s| s.contains("refactor the parser") && s.contains("fix the flaky test")).await;
        t.vt.type_str("flaky");
        t.until("the filtered list", |s| s.contains("fix the flaky test") && !s.contains("refactor the parser")).await;
        insta::assert_snapshot!("resume_filtered", t.snap().await);
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn a_background_task_shows_in_the_task_widget() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": {
                "command": "sleep 2", "run_in_background": true, "description": "nap two seconds" } }] },
            { "text": "started it" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "preset": "full-access" } } });
        let mut t = Term::with(script, cfg, 80, 20).await;
        t.submit("nap").await;
        t.until("the task widget", |s| s.contains("nap two seconds") || s.contains("sleep 2")).await;
    })
    .await
}

/// The trust overlay (SPEC §3.3 part four): a workspace with project resources and no saved
/// decision asks after the first frame; Esc means "Not now".
#[tokio::test]
async fn the_trust_overlay_asks_about_a_folder_with_project_resources() {
    local(async {
        let mut t = Term::build(json!([]), json!({}), json!({ "trust_pending": true }), 80, 24, |env| {
            let skill = env.cwd.join(".mare/skills/demo");
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(skill.join("SKILL.md"), "---\nname: demo\ndescription: d\n---\nbody\n").unwrap();
        })
        .await;
        t.until("the trust overlay", |s| s.contains("Trust this folder?") && s.contains("Trust and load")).await;
        insta::assert_snapshot!("trust_overlay", t.snap().await);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the overlay to close", |s| !s.contains("Trust this folder?")).await;
        drop(t);
        // a git repository without project resources is asked too (Codex onboarding): the
        // question is about the read-only start
        let mut t = Term::build(json!([]), json!({}), json!({ "trust_pending": true }), 80, 24, |env| {
            std::fs::create_dir_all(env.cwd.join(".git")).unwrap();
        })
        .await;
        t.until("the trust overlay", |s| s.contains("Trust this folder?") && s.contains("start each session")).await;
        assert!(!t.screen().contains("project resources"), "{}", t.screen());
    })
    .await
}

/// The statusline marks peer methods the session explicitly allows beyond the default set
/// (SPEC §5.11).
#[tokio::test]
async fn the_statusline_marks_explicitly_allowed_peer_methods() {
    local(async {
        let mut t = Term::with(json!([]), json!({ "peer": { "allow": ["prompt"] } }), 100, 20).await;
        t.until("the peer-allow segment", |s| s.contains("peer: prompt")).await;
    })
    .await
}

/// The statusline counts MCP servers that are still connecting, redrawn on the mcp plugin's
/// events; the segment goes away when none is.
#[tokio::test]
async fn the_statusline_shows_mcp_servers_that_are_connecting() {
    local(async {
        let mut t = Term::with(json!([]), json!({}), 120, 20).await;
        expose(&t.vt.host);
        global(&t.vt.host, "MCP", t.vt.host.service_table("mcp").unwrap());
        exec(
            &t.vt.host,
            r#"CONNECTING = 2
               MCP.status = function()
                 local servers = {}
                 for i = 1, 3 do servers[i] = { name = "s" .. i, state = i <= CONNECTING and "connecting" or "connected" } end
                 return { servers = servers, errors = {} }
               end
               C:emit("mcp/changed", { server = "s1" })"#,
        )
        .await;
        t.until("the segment", |s| s.contains("MCP connecting 2")).await;
        exec(&t.vt.host, r#"CONNECTING = 0 C:emit("mcp/ready", { server = "s1" })"#).await;
        t.until("the segment to go", |s| !s.contains("MCP connecting")).await;
    })
    .await
}

/// SPEC §5.5.1: within 10% of the compaction threshold (from the compact service) the context
/// segment says compaction is coming; below it the segment is only the gauge.
#[tokio::test]
async fn the_statusline_says_compaction_is_approaching() {
    local(async {
        let mut t = Term::with(json!([]), json!({}), 120, 20).await;
        expose(&t.vt.host);
        global(&t.vt.host, "LLM", t.vt.host.service_table("llm").unwrap());
        global(&t.vt.host, "USAGE", t.vt.host.service_table("usage").unwrap());
        global(&t.vt.host, "COMPACT", t.vt.host.service_table("compact").unwrap());
        exec(
            &t.vt.host,
            r#"USED = 50000
               LLM.current = function() return { id = "m", name = "m", context_window = 100000 } end
               USAGE.context_tokens = function() return USED end
               COMPACT.threshold = function() return 80000 end
               C:emit("usage/changed", {})"#,
        )
        .await;
        t.until("the gauge", |s| s.contains("50k/100k")).await;
        assert!(!t.screen().contains("compacts soon"), "{}", t.screen());
        exec(&t.vt.host, r#"USED = 75000 C:emit("usage/changed", {})"#).await;
        t.until("the hint", |s| s.contains("75k/100k") && s.contains("compacts soon")).await;
    })
    .await
}

/// SPEC §6.8: Ctrl+O on a tool call that is already in the scrollback (which an inline UI can't
/// redraw) opens the transcript, expanded and scrolled to that call, saying why.
#[tokio::test]
async fn ctrl_o_on_committed_tool_output_opens_the_transcript_at_it() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "notes.txt" } }] },
            { "text": "read it" }
        ]);
        let mut t = Term::new(script, 80, 20).await;
        let body: String = (1..=30).map(|i| format!("note line {i}\n")).collect();
        std::fs::write(t._env.cwd.join("notes.txt"), body).unwrap();
        t.submit("read the notes").await;
        t.idle().await;
        t.until("the answer", |s| s.contains("read it")).await;
        t.key(KeyCode::Char('o'), Modifiers::CONTROL);
        t.until("the transcript", |s| s.contains("Transcript")).await;
        let s = t.screen();
        assert!(s.contains("already in the scrollback"), "the header says why it opened:\n{s}");
        assert!(!s.contains("Tool output: expanded"), "no claim that the scrollback was expanded:\n{s}");
        assert!(s.contains("notes.txt"), "scrolled to the tool call:\n{s}");
        // Esc returns to the main screen
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the main screen", |s| s.contains("Ask mare")).await;
    })
    .await
}

/// A user message is a full-width bar in the selection color, with the ❯ prompt.
#[tokio::test]
async fn user_messages_are_a_full_width_bar() {
    local(async {
        // This test checks the colored presentation even when the invoking shell uses NO_COLOR.
        // Nextest runs each test in its own process, as required by this suite's environment setup.
        let no_color = std::env::var_os("NO_COLOR");
        unsafe { std::env::remove_var("NO_COLOR") };
        let mut t = Term::new(json!([{ "text": "ok" }]), 60, 16).await;
        if let Some(value) = no_color {
            unsafe { std::env::set_var("NO_COLOR", value) };
        }
        t.submit("hello bar").await;
        t.idle().await;
        let screen = t.parser.screen();
        let row = (0..16u16)
            .find(|&r| screen.contents_between(r, 0, r, 60).contains("❯ hello bar"))
            .expect("the user message row");
        let bg = |c: u16| screen.cell(row, c).map(|c| c.bgcolor()).unwrap_or_default();
        assert_ne!(bg(0), vt100::Color::Default, "the bar starts at the left edge");
        assert_eq!(bg(0), bg(4), "under the text too");
        assert_eq!(bg(0), bg(59), "and reaches the right edge");
    })
    .await
}

/// A narrow status bar keeps the permission-mode badge whole and cuts the rest.
#[tokio::test]
async fn a_narrow_status_bar_keeps_the_mode_badge() {
    local(async {
        let mut t = Term::new(json!([]), 30, 12).await;
        t.until("the status bar", |s| s.contains("READ")).await;
        let s = t.screen();
        let last = s.lines().rfind(|l| !l.trim().is_empty()).unwrap_or_default();
        assert!(last.contains("READ"), "{s}");
        assert!(mare_shared::style::str_width(last.trim_end()) <= 30, "{s}");
    })
    .await
}

/// Scrolling an info overlay past its end doesn't pile up: one Up moves back at once.
#[tokio::test]
async fn info_overlay_scroll_stops_at_the_end() {
    local(async {
        let mut t = Term::new(json!([]), 70, 14).await;
        t.submit("/help").await;
        t.until("the help overlay", |s| s.contains(" of ")).await;
        let footer = |s: &str| {
            let l = s.lines().find(|l| l.contains(" of ") && l.contains('╯')).unwrap_or_default().to_string();
            let words: Vec<&str> = l.split_whitespace().collect();
            let at = words.iter().position(|w| *w == "of").unwrap();
            (words[at - 1].trim_start_matches('─').parse::<usize>().unwrap(), words[at + 1].parse::<usize>().unwrap())
        };
        for _ in 0..200 {
            t.key(KeyCode::Down, Modifiers::NONE);
        }
        t.step().await;
        let (shown, total) = footer(&t.screen());
        assert_eq!(shown, total, "at the end");
        t.key(KeyCode::Up, Modifiers::NONE);
        t.step().await;
        let (shown, _) = footer(&t.screen());
        assert_eq!(shown, total - 1, "one Up moves back one line");
    })
    .await
}

/// Up/Down: a multi-line draft is never replaced by history; a recalled entry keeps browsing.
#[tokio::test]
async fn history_needs_an_empty_input_or_the_untouched_recalled_entry() {
    local(async {
        let mut t = Term::new(json!([{ "text": "a" }, { "text": "b" }]), 70, 16).await;
        t.submit("first prompt").await;
        t.idle().await;
        t.submit("second prompt").await;
        t.idle().await;
        // a draft: Up stays in it
        t.vt.type_str("my draft");
        t.key(KeyCode::Up, Modifiers::NONE);
        t.key(KeyCode::Up, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "my draft");
        // empty input: Up recalls, and the next Up keeps going back
        t.key(KeyCode::End, Modifiers::NONE);
        t.key(KeyCode::Char('u'), Modifiers::CONTROL);
        assert_eq!(t.vt.editor_text(), "");
        t.key(KeyCode::Up, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "second prompt");
        t.key(KeyCode::Up, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "first prompt");
        t.key(KeyCode::Down, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "second prompt");
        // while browsing, Ctrl+R searches the history (outside it, Ctrl+R is the review page):
        // type to filter, Enter puts the entry in the input
        t.ctrl('r');
        t.until("the history search", |s| s.contains("Search history")).await;
        t.vt.type_str("firs");
        t.step().await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("the picked entry", |t| t.vt.editor_text() == "first prompt").await;
        assert!(!t.screen().contains("Search history"));
    })
    .await
}

/// Several large pastes: each placeholder expands to its own content, once.
#[tokio::test]
async fn several_paste_placeholders_submit_their_own_content() {
    local(async {
        let mut t = Term::new(json!([{ "text": "got it" }]), 80, 16).await;
        let a: String = (0..15).map(|i| format!("alpha {i}\n")).collect();
        let b: String = (0..15).map(|i| format!("beta {i}\n")).collect();
        t.vt.paste(&a);
        t.vt.type_str(" and ");
        t.vt.paste(&b);
        let text = t.vt.editor_text();
        assert!(text.contains("[Pasted text #1") && text.contains("[Pasted text #2"), "{text}");
        // past the window in which an Enter right after a paste is ignored (Windows Terminal)
        tokio::time::sleep(mare_tui::paste::GUARD_WINDOW + Duration::from_millis(50)).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        let h = t.history();
        assert!(h.contains("alpha 14") && h.contains("beta 14"), "{h}");
        assert!(!h.contains("[Pasted text"), "{h}");
    })
    .await
}

/// Exiting with a background job still running asks first and lists it; "no" stays, "yes"
/// leaves; without jobs Ctrl+D leaves at once (SPEC §8.1, Kimi 23921e9f2).
#[cfg(unix)]
#[tokio::test]
async fn exit_with_running_background_jobs_asks_first() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        let jobs = t.vt.host.service_table("jobs").unwrap();
        t.vt.host.lua().globals().set("J", jobs).unwrap();
        t.vt.host
            .lua()
            .load(r#"JOB = J:start(nil, { kind = "bash", description = "sleep 30", cmd = "sleep", args = { "30" }, background = true })"#)
            .exec_async()
            .await
            .unwrap();
        t.step().await;
        // the startup notice card would cover the dialog
        t.vt.dismiss_notices();
        t.key(KeyCode::Char('d'), Modifiers::CONTROL);
        t.until("the exit confirmation", |s| s.contains("1 background job is still") && s.contains("sleep 30")).await;
        assert!(!t.vt.quit_requested());
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("the dialog to close", |s| !s.contains("still running")).await;
        assert!(!t.vt.quit_requested(), "answering no stays");
        t.key(KeyCode::Char('d'), Modifiers::CONTROL);
        t.until("the exit confirmation again", |s| s.contains("still running")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        let end = Instant::now() + WAIT;
        while !t.vt.quit_requested() {
            assert!(Instant::now() < end, "confirmed exit never quit; screen:\n{}", t.screen());
            t.step().await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        t.vt.host.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn ctrl_d_without_jobs_exits_at_once() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.key(KeyCode::Char('d'), Modifiers::CONTROL);
        t.step().await;
        assert!(t.vt.quit_requested());
    })
    .await
}

/// SPEC §6.3.1 "都是 Lua 组件": the key hint line, the select frame (search line, empty text) and
/// the confirm dialog come from `mare.ui.KeyHints` / `Select` / `Confirm`; overriding them in Lua
/// changes what the core draws.
#[tokio::test]
async fn overlay_shell_pieces_are_overridable_lua_components() {
    local(async {
        let mut t = Term::new(json!([]), 70, 24).await;
        exec(
            &t.vt.host,
            r#"
            mare.ui.KeyHints.sep = " ~ "
            mare.ui.Select.empty = "(nothing here)"
            function mare.ui.Confirm:render(c)
                return mare.ui.Block(mare.ui.Line({ mare.ui.Span("custom " .. c.prompt) }), { title = "Sure?" })
            end
            "#,
        )
        .await;
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("the key menu", |s| s.contains("─ Keys ─") && s.contains(" of ")).await;
        t.until("the hint line from KeyHints", |s| s.contains("run ~ type search ~ Esc back")).await;
        t.vt.type_str("zzzzqq");
        t.until("the empty text from Select", |s| s.contains("(nothing here)")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the menu to close", |s| !s.contains("(nothing here)")).await;
        // a confirm dialog drawn by the replaced Confirm:render
        let h = t.vt.host.clone();
        let answer =
            tokio::task::spawn_local(async move { eval::<bool>(&h, "return mare.ui.confirm('Delete it?')").await });
        t.until("the custom dialog", |s| s.contains("custom Delete it?") && s.contains("Sure?")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.step().await;
        assert!(answer.await.unwrap(), "y answers yes");
    })
    .await
}

/// SPEC §6.5 / §6.5.2: select mode turns mouse reporting on; a drag in the live area selects
/// text (reverse video) and releasing copies it through the clipboard primitive (OSC 52 here),
/// then the mouse goes back to the terminal.
#[tokio::test]
async fn select_mode_copies_a_drag_in_the_live_area() {
    local(async {
        use mare_tui::tty::{MouseButton, MouseEventKind};
        // the terminal path of the clipboard primitive, on any machine (debug-build seam)
        unsafe { std::env::set_var("MARE_TEST_CLIPBOARD", "osc52") };
        let body: String = (1..=40).map(|i| format!("line {i}\n\n")).collect();
        let mut t = Term::new(json!([{ "text": body }]), 70, 16).await;
        t.submit("fill the screen").await;
        t.idle().await;
        t.vt.action("select-mode");
        t.step().await;
        assert!(t.vt.selecting());
        t.until("the select-mode hints", |s| s.contains("drag select text")).await;
        let screen = t.screen();
        let (row, line) = screen.lines().enumerate().find(|(_, l)| l.contains("Ask mare")).expect("the input box");
        let col = line.find("Ask mare").map(|b| line[..b].chars().count()).unwrap() as u16;
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), col, row as u16);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), col + 7, row as u16);
        t.step().await;
        assert!(t.parser.screen().cell(row as u16, col).unwrap().inverse(), "the selection shows reversed");
        let _ = t.vt.output();
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), col + 7, row as u16);
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        let want = mare_binding::clipboard::osc52_sequence("Ask mare", false).unwrap();
        assert!(out.contains(&want), "OSC 52 with the selected text: {out:?}");
        assert!(out.contains("\x1b[?1002l"), "the mouse is the terminal's again");
        assert!(!t.vt.selecting());
        t.until("the honest report", |s| s.contains("Selection sent to the")).await;
        unsafe { std::env::remove_var("MARE_TEST_CLIPBOARD") };
    })
    .await
}

/// SPEC §6.5: NO_COLOR keeps every color out of the frames (bold and reverse stay).
#[tokio::test]
async fn no_color_writes_no_color_sequences() {
    local(async {
        unsafe { std::env::set_var("NO_COLOR", "1") };
        let mut t = Term::new(json!([{ "text": "plain **bold** `code`" }]), 60, 16).await;
        t.submit("hi").await;
        t.idle().await;
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        // the menu can take more than one frame to appear (Windows CI): wait for it, then move the
        // selection so the next frame redraws the selected row (waiting consumed earlier output)
        t.until("the key menu", |s| s.contains("─ Keys ─")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.vt.frame().await;
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        unsafe { std::env::remove_var("NO_COLOR") };
        for bad in ["[38;", "[48;", "[3m", "[2m"] {
            assert!(!out.contains(bad), "{bad:?} in a NO_COLOR frame: {out:?}");
        }
        assert!(out.contains("\x1b[7m"), "the selected row is reverse video");
    })
    .await
}

/// SPEC §6.5: `reduce_motion` draws a static marker instead of the spinner.
#[tokio::test]
async fn reduce_motion_holds_the_spinner_still() {
    local(async {
        let slow: String = "word ".repeat(60);
        let mut t =
            Term::with(json!([{ "text": slow, "delay_ms": 30 }]), json!({ "reduce_motion": true }), 80, 16).await;
        t.submit("go").await;
        t.until("the working line", |s| {
            s.lines().any(|l| l.trim_start().starts_with("• ") && l.contains("esc to interrupt"))
        })
        .await;
        let spinning = |s: &str| s.chars().any(|c| mare_tui::render::SPINNER.iter().any(|g| g.starts_with(c)));
        assert!(!spinning(&t.screen()), "no braille spinner:\n{}", t.screen());
        t.idle().await;
    })
    .await
}

/// SPEC §6.8: in the model picker Tab edits the highlighted model's reasoning effort; Alt+M
/// cycles the favorite models without the picker.
#[tokio::test]
async fn model_picker_tab_edits_effort_and_alt_m_cycles_favorites() {
    local(async {
        let cfg = json!({ "favorite_models": ["faux/echo", "faux/echo2"], "effort": "low" });
        let mut t = Term::with(json!([]), cfg, 100, 24).await;
        t.key(KeyCode::Char('p'), Modifiers::ALT);
        t.until("the model picker", |s| s.contains("Select model") && s.contains("Tab parameters")).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.until("the effort picker", |s| s.contains("Reasoning effort · faux/echo")).await;
        t.key(KeyCode::End, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("effort high", |s| s.contains("Faux Echo high")).await;
        t.key(KeyCode::Char('m'), Modifiers::ALT);
        t.until("the next favorite", |s| s.contains("Model: faux/echo2 (2/2)")).await;
        t.key(KeyCode::Char('m'), Modifiers::ALT);
        t.until("back to the first", |s| s.contains("Model: faux/echo (1/2)")).await;
    })
    .await
}

/// SPEC §6.8 status bar: changed-file count (and branch) from git, refreshed in the background.
#[tokio::test]
async fn the_status_bar_shows_changed_files_from_git() {
    local(async {
        let prepare = |env: &TestEnv| {
            let git = |args: &[&str]| {
                std::process::Command::new("git").args(args).current_dir(&env.cwd).output().map(|o| o.status.success())
            };
            if !git(&["init", "-q", "-b", "trunk"]).unwrap_or(false) {
                return;
            }
            std::fs::write(env.cwd.join("a.txt"), "a").unwrap();
            std::fs::write(env.cwd.join("b.txt"), "b").unwrap();
        };
        let mut t = Term::build(json!([]), json!({ "icons": "ascii" }), json!({}), 120, 16, prepare).await;
        if !t._env.cwd.join(".git").exists() {
            return; // no git here
        }
        t.until("the changed-file count", |s| s.contains("@ trunk") && s.contains("+- 2")).await;
    })
    .await
}

/// SPEC §6.5: TERM=dumb runs a plain line-by-line session — no escape sequences at all, the
/// answer printed as text.
#[tokio::test]
async fn the_dumb_terminal_session_is_plain_text() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env.host().faux(json!([{ "text": "Hello **there**\n\n- one\n- two" }]));
        b.opts.mode = Mode::Tui;
        let out = mare_cli::testkit::plain_session(b.opts, 60, "hi\n").await.unwrap();
        assert!(!out.contains('\x1b'), "no escape sequences: {out:?}");
        assert!(out.contains("Hello there") && out.contains("one") && out.contains("two"), "{out}");
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// SPEC §6.8.1: Esc, Ctrl+C and Ctrl+D in every state (one test per row group of the table)
// ---------------------------------------------------------------------------------------------

impl Term {
    /// Draw frames until `f(self)` holds (for conditions that aren't screen text).
    async fn until_vt(&mut self, what: &str, f: impl Fn(&mut Self) -> bool) {
        let end = Instant::now() + WAIT;
        loop {
            self.step().await;
            if f(self) {
                return;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}; screen:\n{}", self.screen());
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    fn ctrl(&mut self, c: char) {
        self.key(KeyCode::Char(c), Modifiers::CONTROL);
    }
}

/// Rows 1, 2 and 11 (idle): Esc never clears a draft, single or multi-line; Ctrl+D deletes
/// forward on a draft and exits on an empty input; Ctrl+C clears a draft into the history
/// (the editor's undo, Ctrl+_, restores it) without arming the exit, and on an empty input exits on the second press.
#[tokio::test]
async fn idle_keys_keep_drafts_and_exit_on_two_ctrl_c() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.type_str("my draft");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "my draft", "Esc never clears a draft");
        t.key(KeyCode::Home, Modifiers::NONE);
        t.ctrl('d');
        assert_eq!(t.vt.editor_text(), "y draft", "Ctrl+D deletes the character after the cursor");
        t.ctrl('c');
        t.step().await;
        assert_eq!(t.vt.editor_text(), "");
        assert!(!t.screen().contains("again to exit"), "clearing a draft doesn't arm the exit");
        t.ctrl('_');
        assert_eq!(t.vt.editor_text(), "y draft", "undo brings the cleared draft back");
        t.ctrl('c');
        t.key(KeyCode::Up, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "y draft", "the cleared draft went into the history");
        t.ctrl('c');
        // multi-line (row 11): same as a one-line draft
        t.vt.type_str("line one");
        t.key(KeyCode::Enter, Modifiers::SHIFT);
        t.vt.type_str("line two");
        t.key(KeyCode::Escape, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "line one\nline two");
        t.ctrl('c');
        assert_eq!(t.vt.editor_text(), "");
        // empty: the first Ctrl+C only says how to exit, the second exits
        t.ctrl('c');
        t.until("the exit hint", |s| s.contains("Press Ctrl+C again to exit")).await;
        assert!(!t.vt.quit_requested());
        t.ctrl('c');
        assert!(t.vt.quit_requested(), "two presses within 2 s exit");
    })
    .await
}

/// Row 3 (an answer streaming): Ctrl+D never exits (it says how to stop); Ctrl+C clears a draft
/// before it interrupts; Esc interrupts and gives the queued messages back above the draft; the
/// interrupt marker for the model never shows; only after the interrupt does Ctrl+C arm the exit.
#[tokio::test]
async fn streaming_keys_interrupt_and_give_queued_messages_back() {
    local(async {
        let slow = "z".repeat(4000);
        let mut t = Term::new(json!([{ "text": slow, "delay_ms": 20 }]), 80, 24).await;
        t.submit("go slowly").await;
        t.until("streaming", |s| s.contains("zzzzzzzz")).await;
        t.ctrl('d');
        t.until("the stop hint", |s| s.contains("Ctrl+C to stop")).await;
        assert!(!t.vt.quit_requested() && t.vt.busy(), "Ctrl+D doesn't exit or stop while working");
        t.vt.type_str("queued message");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the queued message", |s| s.contains("↳ queued message")).await;
        t.vt.type_str("scratch");
        t.ctrl('c');
        t.step().await;
        assert_eq!(t.vt.editor_text(), "", "a draft is cleared first");
        assert!(t.vt.busy(), "…without interrupting");
        t.vt.type_str("my draft");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("the turn to end", |t| !t.vt.busy()).await;
        t.until_vt("the queue back in the input", |t| t.vt.editor_text() == "queued message\n\nmy draft").await;
        t.until("the interrupted answer", |s| s.contains("Interrupted")).await;
        let h = t.history();
        assert!(!h.contains("turn_aborted"), "the model-only marker never shows:\n{h}");
        t.ctrl('c');
        assert_eq!(t.vt.editor_text(), "");
        t.ctrl('c');
        t.until("the exit hint", |s| s.contains("Press Ctrl+C again to exit")).await;
        assert!(!t.vt.quit_requested(), "the interrupt didn't count toward the exit");
    })
    .await
}

/// SPEC §6.8: with messages queued, ↑ selects one (↑/↓ move), Enter loads it into the input,
/// Enter saves it back at the same place, Esc puts it back unchanged and never interrupts the
/// turn, Delete removes the selected one; the queue handed back by an interrupt is in order.
#[tokio::test]
async fn a_queued_message_is_chosen_and_edited_in_place() {
    local(async {
        let slow = "z".repeat(4000);
        let mut t = Term::new(json!([{ "text": slow, "delay_ms": 20 }]), 80, 24).await;
        t.submit("go slowly").await;
        t.until("streaming", |s| s.contains("zzzzzzzz")).await;
        for m in ["first", "second", "third"] {
            t.vt.type_str(m);
            t.key(KeyCode::Enter, Modifiers::NONE);
            t.until("the message queued", |s| s.contains(&format!("↳ {m}"))).await;
        }
        // ↑ selects the newest, ↑ again the one before it
        t.key(KeyCode::Up, Modifiers::NONE);
        t.until("the newest selected", |s| s.contains("▸ third")).await;
        t.key(KeyCode::Up, Modifiers::NONE);
        t.until("the one before selected", |s| s.contains("▸ second") && s.contains("↳ third")).await;
        // Enter loads it; Esc puts it back unchanged and the turn goes on
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("the message in the input", |t| t.vt.editor_text() == "second").await;
        t.until("marked as being edited", |s| s.contains("✎ second") && s.contains("(editing)")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("the input empty again", |t| t.vt.editor_text().is_empty()).await;
        t.until("the queue unchanged", |s| s.contains("↳ second") && !s.contains("(editing)")).await;
        assert!(t.vt.busy(), "Esc on a queue edit never interrupts the turn");
        // edit "second" and save it: same place, new text, nothing new queued
        t.key(KeyCode::Up, Modifiers::NONE);
        t.key(KeyCode::Up, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("the message in the input", |t| t.vt.editor_text() == "second").await;
        t.vt.type_str(" edited");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the edit saved", |s| s.contains("↳ second edited") && !s.contains("(editing)")).await;
        t.until_vt("the input empty", |t| t.vt.editor_text().is_empty()).await;
        // Delete removes the selected one
        t.key(KeyCode::Up, Modifiers::NONE);
        t.key(KeyCode::Up, Modifiers::NONE);
        t.key(KeyCode::Up, Modifiers::NONE);
        t.until("the oldest selected", |s| s.contains("▸ first")).await;
        t.key(KeyCode::Delete, Modifiers::NONE);
        t.until("it removed", |s| !s.contains("first") && s.contains("▸ second edited")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        assert!(t.vt.busy(), "Esc leaves the selection without interrupting");
        // the interrupt hands back what is left, in order
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("the turn to end", |t| !t.vt.busy()).await;
        t.until_vt("the queue back in the input", |t| t.vt.editor_text() == "second edited\n\nthird").await;
    })
    .await
}

/// Whether a process runs with exactly this command line (`ps`, macOS and Linux).
#[cfg(unix)]
fn process_running(command_line: &str) -> bool {
    let out = std::process::Command::new("ps").args(["-axo", "args="]).output().expect("ps");
    String::from_utf8_lossy(&out.stdout).lines().any(|l| l.trim() == command_line)
}

/// Row 4 (a command running): Esc interrupts and the working line says how to force the stop;
/// Ctrl+C then forces it (the real SIGKILL is covered in tui_pty.rs).
#[cfg(unix)]
#[tokio::test]
async fn a_running_command_stops_on_esc_and_ctrl_c_forces_it() {
    local(async {
        // The shell runs `trap` before it starts the sleep, so a process whose whole command line
        // is this (odd) `sleep` says the traps are in place: a stop sent earlier kills the shell
        // at once and never shows "stopping…" (a race under load). The tool's sandbox lets the
        // command write no marker file, and its output is shown only when it ends.
        const NAP: &str = "sleep 30.25";
        let script = json!([
            // ignores every polite signal (Linux stops start with INT/HUP, macOS with TERM), so
            // the stop always reaches "stopping…" and only the second Ctrl+C's SIGKILL ends it; a
            // command that exits on the first signal rightly shows "interrupted" at once
            { "tool_calls": [{ "name": "bash", "arguments": { "command": format!("trap '' INT TERM HUP; {NAP}"), "description": "nap" } }] },
            { "text": "unreachable" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "preset": "full-access" } } });
        let mut t = Term::with(script, cfg, 80, 20).await;
        t.submit("nap").await;
        t.until("the command running", |s| s.contains("esc to interrupt") && s.contains("nap")).await;
        t.until_vt("the command to have set its traps", |_| process_running(NAP)).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the stopping hint", |s| s.contains("stopping… (Ctrl+C again to force)")).await;
        // a forced stop reaches only trees already registered (or registering within 3 s)
        t.until_vt("the cancellation to reach the command's process tree", |_| mare_binding::stopping::active()).await;
        t.ctrl('c');
        t.until_vt("the turn to end", |t| !t.vt.busy()).await;
        assert!(!t.vt.quit_requested());
    })
    .await
}

/// Row 5 (the approval dialog): Esc denies this call and the turn goes on; Ctrl+C denies and
/// ends the turn.
#[tokio::test]
async fn approval_esc_denies_the_call_and_ctrl_c_also_stops_the_turn() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "A" } }] },
            { "text": "went on after the denial" },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "b.txt", "content": "B" } }] },
            { "text": "never said" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut t = Term::with(script, cfg, 80, 24).await;
        let cwd = t._env.cwd.clone();
        t.submit("write a").await;
        t.until("the approval dialog", |s| s.contains("Allow once") && s.contains("deny and stop")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.idle().await;
        assert!(!cwd.join("a.txt").exists());
        assert!(t.history().contains("went on after the denial"), "Esc denies the call, the turn goes on");
        t.submit("write b").await;
        t.until("the second dialog", |s| s.contains("Allow once")).await;
        t.ctrl('c');
        t.idle().await;
        assert!(!cwd.join("b.txt").exists());
        let h = t.history();
        assert!(!h.contains("never said"), "Ctrl+C ends the turn:\n{h}");
        assert!(!t.vt.quit_requested());
    })
    .await
}

/// Rows 6 and 7: an overlay closes on Esc or Ctrl+C and ignores Ctrl+D; the completion menu
/// closes on Esc or Ctrl+C (never an interrupt, never clearing the input) and ignores Ctrl+D.
#[tokio::test]
async fn overlays_and_the_completion_menu_take_esc_and_ctrl_c_first() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.dismiss_notices();
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("the key menu", |s| s.contains("clear-or-quit")).await;
        t.ctrl('d');
        t.step().await;
        assert!(t.screen().contains("clear-or-quit") && !t.vt.quit_requested(), "Ctrl+D does nothing over an overlay");
        t.ctrl('c');
        t.until("the menu to close", |s| s.contains("Ask mare")).await;
        assert!(!t.screen().contains("again to exit"), "closing the overlay isn't half an exit");
        // the Ctrl+T transcript closes on Ctrl+C too
        t.ctrl('t');
        t.step().await;
        t.ctrl('c');
        t.until("back from the transcript", |s| s.contains("Ask mare")).await;
        for key in ['\x1b', 'c'] {
            t.vt.type_str("/");
            t.until("the completion menu", |s| s.contains("/compact")).await;
            t.ctrl('d');
            t.step().await;
            assert_eq!(t.vt.editor_text(), "/", "Ctrl+D does nothing with the menu open");
            if key == '\x1b' {
                t.key(KeyCode::Escape, Modifiers::NONE);
            } else {
                t.ctrl('c');
            }
            t.until("the menu to close", |s| !s.contains("/compact")).await;
            assert_eq!(t.vt.editor_text(), "/", "only the menu closes");
            t.key(KeyCode::Backspace, Modifiers::NONE);
        }
        assert!(!t.vt.quit_requested());
    })
    .await
}

/// Row 8 (`!` shell mode): Esc on a bare `!` leaves the mode; Esc aborts a running `!cmd` (and
/// isn't half a double-Esc); Ctrl+C aborts one too.
#[cfg(unix)]
#[tokio::test]
async fn shell_mode_esc_leaves_it_and_esc_or_ctrl_c_abort_the_command() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.type_str("!");
        t.key(KeyCode::Escape, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "", "Esc on an empty shell line leaves shell mode");
        t.vt.type_str("!ls");
        t.key(KeyCode::Escape, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "!ls", "with a command typed, Esc keeps it");
        t.ctrl('c');
        for stop in ['\x1b', 'c'] {
            let t0 = Instant::now();
            t.submit("!sleep 30").await;
            t.until("the command running", |s| s.contains("Running sleep 30")).await;
            if stop == '\x1b' {
                t.key(KeyCode::Escape, Modifiers::NONE);
            } else {
                t.ctrl('c');
            }
            t.until_vt("the command to stop", |t| !t.vt.busy()).await;
            assert!(t0.elapsed() < Duration::from_secs(25), "the stop waited for the 30 s sleep");
            t.until("the abort note", |s| s.contains("[command aborted]")).await;
            if stop == '\x1b' {
                // had the aborting Esc counted, this one would complete a double-Esc (/undo)
                t.vt.dismiss_notices();
                t.key(KeyCode::Escape, Modifiers::NONE);
                for _ in 0..5 {
                    t.step().await;
                }
                assert!(!t.screen().contains("Nothing to undo"), "the abort wasn't half a double-Esc");
                tokio::time::sleep(Duration::from_millis(700)).await;
            }
        }
    })
    .await
}

/// Row 9 (compaction running): Esc cancels it quietly — no error, the conversation as it was.
#[tokio::test]
async fn esc_cancels_a_compaction_without_an_error() {
    local(async {
        let slow = format!("## Summary\n{}", "s".repeat(4000));
        let script = json!([{ "text": "a1" }, { "text": "a2" }, { "text": slow, "delay_ms": 20 }]);
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let mut t = Term::with(script, cfg, 80, 24).await;
        t.submit("one").await;
        t.idle().await;
        t.submit("two").await;
        t.idle().await;
        t.submit("/compact").await;
        t.until("the compaction running", |s| s.contains("Compacting conversation")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the quiet cancel", |s| s.contains("Compaction cancelled")).await;
        t.until_vt("the working line to go", |t| !t.vt.busy()).await;
        let s = t.screen();
        assert!(!s.contains("failed") && !s.contains("skipped") && !s.contains("incomplete"), "{s}");
        let h = t.history();
        assert!(h.contains("a1") && h.contains("a2") && !h.contains("Compacted conversation"), "{h}");
    })
    .await
}

/// "另外": with a selection in the live area, Ctrl+C copies it — no clear, no interrupt.
#[tokio::test]
async fn ctrl_c_with_a_selection_copies_it() {
    local(async {
        use mare_tui::tty::{MouseButton, MouseEventKind};
        unsafe { std::env::set_var("MARE_TEST_CLIPBOARD", "osc52") };
        // a full screen puts the live area at the bottom, where select mode maps mouse rows
        let body: String = (1..=40).map(|i| format!("line {i}\n\n")).collect();
        let mut t = Term::new(json!([{ "text": body }]), 70, 16).await;
        t.submit("fill the screen").await;
        t.idle().await;
        t.vt.type_str("keep me");
        t.vt.action("select-mode");
        t.until("the select-mode hints", |s| s.contains("drag select text")).await;
        let screen = t.screen();
        let (row, line) = screen.lines().enumerate().find(|(_, l)| l.contains("keep me")).expect("the input");
        let col = line.find("keep me").map(|b| line[..b].chars().count()).unwrap() as u16;
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), col, row as u16);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), col + 3, row as u16);
        t.step().await;
        let _ = t.vt.output();
        t.ctrl('c');
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        assert!(out.contains(&mare_binding::clipboard::osc52_sequence("keep", false).unwrap()), "{out:?}");
        assert_eq!(t.vt.editor_text(), "keep me", "the draft stays");
        assert!(!t.vt.selecting());
        unsafe { std::env::remove_var("MARE_TEST_CLIPBOARD") };
    })
    .await
}

/// SPEC §6.8.1 "界面上不显示这条内部标记": replaying a session (resume, /tree) shows `!cmd`
/// messages as commands, notifications as one-line notices, and never `<turn_aborted>` — an
/// interrupted turn reads "⎿ Interrupted" as it did live, once, whether it was cut off mid-answer
/// or mid-tool (no aborted answer in front of the marker).
#[tokio::test]
async fn replayed_sessions_show_no_internal_markers() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        let msgs = json!([
            { "role": "user", "content": [{ "type": "text", "text": "a real prompt" }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "half an answer" }], "stop_reason": "aborted" },
            { "role": "user", "notification": true, "turn_aborted": true, "content": [{ "type": "text",
              "text": "<turn_aborted>The user interrupted the previous turn.</turn_aborted>" }] },
            { "role": "user", "content": [{ "type": "text", "text": "run a tool" }] },
            { "role": "assistant", "content": [{ "type": "tool_call", "id": "c1", "name": "nap", "arguments": {} }],
              "stop_reason": "tool_use" },
            { "role": "tool_result", "tool_call_id": "c1", "tool_name": "nap", "is_error": true,
              "content": [{ "type": "text", "text": "Aborted" }] },
            { "role": "user", "notification": true, "turn_aborted": true, "content": [{ "type": "text",
              "text": "<turn_aborted>The user interrupted the previous turn.</turn_aborted>" }] },
            { "role": "user", "shell": true, "content": [{ "type": "text",
              "text": "<bash command=\"echo hi\" exit_code=\"0\">\nhi\n</bash>" }] },
            { "role": "user", "notification": true, "content": [{ "type": "text",
              "text": "[background job bash-1 finished: completed — nap]\nmore detail" }] }
        ]);
        t.vt.host.emit_json("session/loaded", json!({ "messages": msgs })).await;
        t.until("the replay", |s| s.contains("background job bash-1")).await;
        let h = t.history();
        assert!(!h.contains("turn_aborted") && !h.contains("<bash"), "{h}");
        assert!(h.contains("! echo hi") && !h.contains("more detail"), "{h}");
        let marks: Vec<_> = h.lines().filter(|l| l.contains("Interrupted")).collect();
        assert_eq!(marks.len(), 2, "one per interrupted turn:\n{h}");
        let (answer, tool) = (h.find("half an answer").unwrap(), h.find("run a tool").unwrap());
        let first = h.find("Interrupted").unwrap();
        assert!(answer < first && first < tool && h.rfind("Interrupted").unwrap() > tool, "{h}");
    })
    .await
}

/// SPEC §6.4.1 "窗口缩放" (Codex): every resize clears the scrollback (CSI 3J) and replays the
/// whole conversation at the new width — one copy of it in the terminal, however often the
/// window changes (the old "visible" replay left a screenful behind per resize).
#[tokio::test]
async fn resizing_keeps_one_copy_of_the_conversation() {
    local(async {
        let para = "alpha bravo charlie delta echo foxtrot golf hotel india juliett kilo lima mike \
                    november oscar papa quebec romeo sierra tango uniform victor whiskey xray yankee zulu";
        let mut t = Term::new(json!([{ "text": para }, { "text": "second answer" }]), 90, 12).await;
        t.submit("first").await;
        t.idle().await;
        t.submit("second").await;
        t.idle().await;
        for (w, h) in [(40, 12), (90, 12), (60, 10), (90, 12)] {
            t.resize(w, h).await;
            let hist = t.history();
            assert_eq!(hist.matches("zulu").count(), 1, "{w}x{h}:\n{hist}");
            assert_eq!(hist.matches("second answer").count(), 1, "{w}x{h}:\n{hist}");
        }
        t.vt.dismiss_notices();
        t.step().await;
        insta::assert_snapshot!("resize_full_replay", trimmed(&t.history()));
    })
    .await
}

/// Row 4b: under a running shell command the working line names the key that moves it to the
/// background; Ctrl+B does it and the turn goes on. Inside tmux (Ctrl+B is its prefix: tmux
/// passes it on after two presses) the hint asks for two presses and names the conflict.
#[cfg(unix)]
#[tokio::test]
async fn ctrl_b_moves_a_running_command_to_the_background() {
    local(async {
        let cfg = json!({ "plugins": { "permissions": { "preset": "full-access" } } });
        for tmux in [false, true] {
            let script = json!([
                { "tool_calls": [{ "name": "bash", "arguments": { "command": "sleep 30", "description": "long nap" } }] },
                { "text": "carried on" }
            ]);
            if tmux {
                unsafe { std::env::set_var("TMUX", "/tmp/tmux-test,1,0") };
            }
            let mut t = Term::with(script, cfg.clone(), 120, 20).await;
            if tmux {
                unsafe { std::env::remove_var("TMUX") };
            }
            t.submit("nap").await;
            let want = if tmux { "ctrl+b ctrl+b to run in background (tmux prefix)" } else { "· ctrl+b to run in background" };
            t.until("the background hint", |s| s.contains(want)).await;
            t.ctrl('b');
            t.idle().await;
            let h = t.history();
            assert!(h.contains("carried on") && h.contains("moved to background job"), "{h}");
        }
    })
    .await
}

/// The resumed view is the live view (SPEC §6.8.1): `Ran cmd` (not `Bash(cmd)`), exploration
/// grouped under a count header (`Read 1 file`); a failed call has the error style and its exit code (Kimi, Codex); a
/// long output shows its last lines (Codex).
#[tokio::test]
async fn replayed_tool_calls_look_like_the_live_ones() {
    local(async {
        let mut t = Term::new(json!([]), 80, 30).await;
        let long: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let call = |id: &str, cmd: &str| json!({ "type": "tool_call", "id": id, "name": "bash", "arguments": { "command": cmd } });
        let result = |id: &str, text: &str, code: i64| json!({ "role": "tool_result", "tool_call_id": id, "tool_name": "bash",
            "content": [{ "type": "text", "text": text }], "is_error": code != 0, "details": { "code": code, "output": text } });
        let msgs = json!([
            { "role": "user", "content": [{ "type": "text", "text": "go" }] },
            { "role": "assistant", "content": [call("c1", "seq 20"), call("c2", "cat missing.txt")] },
            result("c1", &long, 0),
            result("c2", "cat: missing.txt: No such file or directory", 1),
            { "role": "assistant", "content": [call("c3", "make build")] },
            result("c3", "error: no rule\n", 2),
            { "role": "assistant", "content": [{ "type": "text", "text": "all done" }] }
        ]);
        t.vt.host.emit_json("session/loaded", json!({ "messages": msgs })).await;
        t.until("the replay", |s| s.contains("all done")).await;
        let h = t.history();
        assert!(h.contains("Ran seq 20") && !h.contains("Bash("), "the live form:\n{h}");
        assert!(h.contains("line 20") && !h.contains("line 1\n"), "the last lines, not the first:\n{h}");
        assert!(h.contains("Read 1 file") && h.contains("Read missing.txt (exit 1)"), "a failed read:\n{h}");
        assert!(h.contains("Ran make build (exit 2)"), "a failed command:\n{h}");
        // the exit code is in the error color
        let screen = t.parser.screen();
        let (rows, cols) = screen.size();
        let red = (0..rows.get()).find_map(|r| {
            let row: String = (0..cols.get()).filter_map(|c| screen.cell(r, c).map(|x| x.contents())).collect();
            let c = row.find("(exit 2)")?;
            screen.cell(r, row[..c].chars().count() as u16 + 1).map(|x| x.fgcolor())
        });
        assert!(matches!(red, Some(c) if c != vt100::Color::Default), "exit code uncolored: {red:?}");
    })
    .await
}

/// Consecutive reads, searches and listings are one group whose header counts them (Claude Code's
/// "Read 3 files, searched 2 patterns"): a file read twice is one file, singular and plural.
#[tokio::test]
async fn an_exploration_group_header_counts_what_was_read_and_searched() {
    local(async {
        let mut t = Term::new(json!([]), 80, 30).await;
        let call = |id: &str, cmd: &str| json!({ "type": "tool_call", "id": id, "name": "bash", "arguments": { "command": cmd } });
        let result = |id: &str| json!({ "role": "tool_result", "tool_call_id": id, "tool_name": "bash",
            "content": [{ "type": "text", "text": "ok" }], "is_error": false, "details": { "code": 0, "output": "ok" } });
        let cmds = ["cat a.txt", "cat b.txt", "cat a.txt", "rg foo src", "ls docs"];
        let calls: Vec<_> = cmds.iter().enumerate().map(|(i, c)| call(&format!("c{i}"), c)).collect();
        let mut msgs = vec![
            json!({ "role": "user", "content": [{ "type": "text", "text": "go" }] }),
            json!({ "role": "assistant", "content": calls }),
        ];
        msgs.extend((0..cmds.len()).map(|i| result(&format!("c{i}"))));
        msgs.push(json!({ "role": "assistant", "content": [{ "type": "text", "text": "all done" }] }));
        t.vt.host.emit_json("session/loaded", json!({ "messages": msgs })).await;
        t.until("the replay", |s| s.contains("all done")).await;
        let h = t.history();
        assert!(h.contains("Read 2 files, searched 1 pattern, listed 1 directory"), "the counts:\n{h}");
        assert!(!h.contains("Explored"), "no bare header:\n{h}");
    })
    .await
}

/// On exit the TUI prints how to come back (Claude Code, Codex, Kimi): only once the session
/// is on disk.
#[tokio::test]
async fn exit_names_the_command_that_resumes_the_session() {
    local(async {
        let mut t = Term::new(json!([{ "text": "hello back" }]), 80, 20).await;
        assert_eq!(t.vt.resume_hint().await, None, "an empty session has nothing to resume");
        t.submit("hello").await;
        t.idle().await;
        let hint = t.vt.resume_hint().await.expect("a hint after a turn");
        global(&t.vt.host, "S", t.vt.host.service_table("session").unwrap());
        let id: String = eval(&t.vt.host, "return S:info().id").await;
        assert_eq!(hint, format!("Resume this session with: mare -r {id}"));
    })
    .await
}

/// Paste-burst detection (on by default on Windows, whose console may not bracket pastes) with
/// keys arriving at paste speed: the Enters inside the burst are newlines, not submits; an Enter
/// typed after a pause submits the whole text.
#[tokio::test]
async fn an_unbracketed_paste_keeps_its_newlines() {
    local(async {
        let mut t = Term::new(json!([{ "text": "got it" }]), 80, 20).await;
        t.vt.set_paste_burst(true);
        t.ended = t.vt.turns_ended();
        // one key event after another, as fast as a terminal delivers a paste
        t.vt.type_str("first line\nsecond line\nthird");
        t.step().await;
        assert_eq!(t.vt.editor_text(), "first line\nsecond line\nthird", "a pasted Enter submitted");
        assert!(!t.vt.busy());
        // a person's Enter, after the burst window (120 ms) closed
        tokio::time::sleep(Duration::from_millis(250)).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        t.until("the answer", |s| s.contains("got it")).await;
        assert!(t.history().contains("third"), "{}", t.history());
    })
    .await
}

// --- batch U2a: command overlays (the commands half; Lua-level tests are in suite::commands) ---

/// /context is an overlay (it stayed 6 seconds as a toast before): the summary, free-space and
/// total rows stay on screen until a key closes it.
#[tokio::test]
async fn context_is_an_overlay_with_free_space_and_a_total() {
    local(async {
        let mut t = Term::new(json!([]), 90, 30).await;
        t.submit("/context").await;
        t.until("the /context overlay", |s| s.contains("Free space") && s.contains("Compaction summary")).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        t.step().await;
        assert!(t.screen().contains("Free space"), "still open: {}", t.screen());
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the overlay to close", |s| !s.contains("Free space")).await;
    })
    .await
}

/// /hotkeys lists each binding's description and the editor's own keys (Ctrl+W …), not action ids.
#[tokio::test]
async fn hotkeys_list_descriptions_and_the_editor_keys() {
    local(async {
        let mut t = Term::new(json!([]), 100, 60).await;
        t.submit("/hotkeys").await;
        t.until("the key list", |s| s.contains("Input editor")).await;
        let s = t.screen();
        assert!(s.contains("Ctrl+T") && s.contains("expanded transcript"), "{s}");
        assert!(s.contains("Ctrl+W") && s.contains("delete the word before the cursor"), "{s}");
        assert!(!s.contains("<C-t>"), "keys are written out: {s}");
    })
    .await
}

/// /statusline toggles a segment and remembers it: hiding the mode capsule removes READ/AUTO.
#[tokio::test]
async fn statusline_picker_hides_a_segment_and_saves_it() {
    local(async {
        let mut t = Term::new(json!([]), 90, 24).await;
        t.until("the mode capsule", |s| s.contains("READ") || s.contains("AUTO")).await;
        t.submit("/statusline").await;
        t.until("the segment picker", |s| s.contains("[x] mode")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("mode unticked", |s| s.contains("[ ] mode")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the capsule gone", |s| !s.contains("[ ] mode") && !s.contains("READ") && !s.contains("AUTO")).await;
        let state = std::fs::read_to_string(t._env.home.path().join("state/state.json")).unwrap();
        assert!(state.contains("statusline_hidden") && state.contains("mode"), "{state}");
    })
    .await
}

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
        let mut vt = Vt::new(opts, 80, 24).await.unwrap();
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
        let messages: String = eval(&vt.host, "return mare.json.encode(AG:messages(nil))").await;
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
        let mut opts = env.host().faux(json!([])).args(json!({ "trust_pending": true })).opts;
        opts.mode = Mode::Tui;
        let mut vt = Vt::new(opts, 80, 24).await.unwrap();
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
        let messages: String = eval(&vt.host, "return mare.json.encode(AG:messages(nil))").await;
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
        let mut vt = Vt::new(opts, 80, 24).await.unwrap();
        vt.type_str("must not be sent");
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        let mut parser = vt100::Parser::new(nz(24), nz(80), 2000);
        pump_until(&mut vt, &mut parser, "missing startup error", |_, s| s.contains("Startup blocked")).await;
        assert_eq!(vt.turns_ended(), 0, "prompt ran despite failed resume");
        assert_eq!(vt.editor_text(), "must not be sent", "the text stays in the input box");
        global(&vt.host, "AG", vt.host.service_table("agent").unwrap());
        let messages: String = eval(&vt.host, "return mare.json.encode(AG:messages(nil))").await;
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
        let mut vt = Vt::new(opts, 80, 24).await.unwrap();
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

/// Draw frames until `done(vt, screen)` holds (WAIT at most).
async fn pump_until(vt: &mut Vt, parser: &mut vt100::Parser, what: &str, mut done: impl FnMut(&mut Vt, &str) -> bool) {
    let deadline = Instant::now() + WAIT;
    loop {
        vt.frame().await;
        parser.process(&vt.output());
        let screen = parser.screen().contents();
        if done(vt, &screen) {
            return;
        }
        assert!(Instant::now() < deadline, "{what}: {screen}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A few more frames: anything that would start on its own has had the chance to.
async fn settle(vt: &mut Vt, parser: &mut vt100::Parser) {
    for _ in 0..10 {
        vt.frame().await;
        parser.process(&vt.output());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Two earlier sessions of the workspace (ids `sa`, `sb`), written as files.
fn write_two_sessions(env: &TestEnv) {
    let dir = env.home.path().join("state/sessions").join(mare_store::cwd_slug(&env.cwd));
    std::fs::create_dir_all(&dir).unwrap();
    // The index orders sessions by their last update, which for these (timestamp-less) files is
    // the file's mtime in ms: two files written back to back can share one, and then their order
    // is arbitrary. Pin it: `sb` is newer than `sa`, both older than a file written afterwards.
    let now = std::time::SystemTime::now();
    for (file, id, text, age) in [
        ("2026-01-01T00-00-00_aaa.jsonl", "sa", "refactor the parser", 20),
        ("2026-01-02T00-00-00_bbb.jsonl", "sb", "fix the flaky test", 10),
    ] {
        let lines = [
            json!({ "type": "session", "version": 2, "id": id, "cwd": env.cwd }),
            json!({ "type": "message", "id": format!("{id}-1"), "parent": null,
                "message": { "role": "user", "content": [{ "type": "text", "text": text }] } }),
        ];
        let path = dir.join(file);
        std::fs::write(&path, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.set_modified(now - Duration::from_secs(age)).unwrap();
    }
}

/// `mare -r <text>` that is not a full session id opens the picker with the text as the search
/// (Claude Code, v2.1.322 `claude -r f7cb2b23`): nothing fitting shows "(no matches)", the first
/// Esc clears the search and shows the whole list, the second leaves for a new session. Not a
/// startup error.
#[tokio::test]
async fn resume_with_text_opens_the_picker_searching_it() {
    local(async {
        let env = TestEnv::new().await;
        write_two_sessions(&env);
        let mut opts = env.host().faux(json!([])).args(json!({ "resume": "nosuchtext" })).opts;
        opts.mode = Mode::Tui;
        let mut vt = Vt::new(opts, 100, 24).await.unwrap();
        let mut parser = vt100::Parser::new(nz(24), nz(100), 2000);
        pump_until(&mut vt, &mut parser, "the empty search", |_, s| s.contains("(no matches)")).await;
        let screen = parser.screen().contents();
        assert!(screen.contains("Resume session") && screen.contains("nosuchtext"), "{screen}");
        vt.key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "the whole list", |_, s| {
            s.contains("refactor the parser") && s.contains("fix the flaky test") && !s.contains("(no matches)")
        })
        .await;
        vt.key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "startup did not finish", |vt, _| !vt.starting()).await;
        let screen = parser.screen().contents();
        assert!(!screen.contains("Startup blocked") && !screen.contains("no session matches"), "{screen}");
        assert!(crate_resume_error(&vt).await.is_none());
        vt.host.shutdown().await;
    })
    .await
}

/// The search text can match: only those sessions are listed, and Enter resumes the one on.
#[tokio::test]
async fn resume_with_text_lists_the_matches_and_resumes_one() {
    local(async {
        let env = TestEnv::new().await;
        write_two_sessions(&env);
        let mut opts = env.host().faux(json!([])).args(json!({ "resume": "flaky" })).opts;
        opts.mode = Mode::Tui;
        let mut vt = Vt::new(opts, 100, 24).await.unwrap();
        let mut parser = vt100::Parser::new(nz(24), nz(100), 2000);
        pump_until(&mut vt, &mut parser, "the matching list", |_, s| {
            s.contains("fix the flaky test") && !s.contains("refactor the parser")
        })
        .await;
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "startup did not finish", |vt, _| !vt.starting()).await;
        global(&vt.host, "SS", vt.host.service_table("session").unwrap());
        let id: String = eval(&vt.host, "return SS:info(nil).id").await;
        assert_eq!(id, "sb");
        vt.host.shutdown().await;
    })
    .await
}

/// A full session id resumes at once, with no picker.
#[tokio::test]
async fn resume_with_a_full_id_skips_the_picker() {
    local(async {
        let env = TestEnv::new().await;
        write_two_sessions(&env);
        let mut opts = env.host().faux(json!([])).args(json!({ "resume": "sa" })).opts;
        opts.mode = Mode::Tui;
        let mut vt = Vt::new(opts, 100, 24).await.unwrap();
        let mut parser = vt100::Parser::new(nz(24), nz(100), 2000);
        pump_until(&mut vt, &mut parser, "startup did not finish", |vt, _| !vt.starting()).await;
        assert!(!parser.screen().contents().contains("Resume session"), "{}", parser.screen().contents());
        global(&vt.host, "SS", vt.host.service_table("session").unwrap());
        let id: String = eval(&vt.host, "return SS:info(nil).id").await;
        assert_eq!(id, "sa");
        vt.host.shutdown().await;
    })
    .await
}

/// Whether a reconcile of the session index has finished (it stamps `reconciled_at`).
fn reconciled(index: &std::path::Path) -> bool {
    let Ok(c) = rusqlite::Connection::open_with_flags(index, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return false;
    };
    c.query_row("SELECT v FROM kv WHERE k = 'reconciled_at'", [], |r| r.get::<_, i64>(0)).is_ok()
}

/// The picker opens on the index and catches up behind it: sessions another process wrote
/// since (here: after startup) show up in the open picker, which stays open with the cursor on the same session.
#[tokio::test]
async fn the_resume_picker_refreshes_when_the_background_reconcile_finds_sessions() {
    local(async {
        let mut t = Term::build(json!([]), json!({}), json!({}), 100, 24, write_two_sessions).await;
        // Startup is over and the startup reconcile has run to its end (it stamps `reconciled_at`
        // when it finishes): the third session is written only after that. While the reconcile
        // is still going, a file written now can be picked up by the first read of the open
        // picker (no refresh to test) or be missed by a reconcile the picker joins.
        t.until_vt("startup to finish", |t| !t.vt.starting()).await;
        let index = t._env.home.path().join("state/sessions/index.sqlite");
        let end = Instant::now() + WAIT;
        while !reconciled(&index) {
            assert!(Instant::now() < end, "the startup reconcile never finished");
            t.step().await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(eval::<i64>(&t.vt.host, "return select(2, mare.store.index_read({ scope = 'all' }))").await, 2);
        // the plugin takes the finished reconcile's result a few frames later
        for _ in 0..20 {
            t.step().await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let dir = t._env.home.path().join("state/sessions").join(mare_store::cwd_slug(&t._env.cwd));
        let lines = [
            json!({ "type": "session", "version": 2, "id": "sc", "cwd": t._env.cwd }),
            json!({ "type": "message", "id": "sc-1", "parent": null,
                "message": { "role": "user", "content": [{ "type": "text", "text": "write the changelog" }] } }),
        ];
        std::fs::write(
            dir.join("2026-01-03T00-00-00_ccc.jsonl"),
            lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
        )
        .unwrap();
        t.submit("/resume").await;
        t.until("all three sessions in the open picker", |s| {
            s.contains("Resume session")
                && s.contains("write the changelog")
                && s.contains("refactor the parser")
                && s.contains("fix the flaky test")
        })
        .await;
        // the refresh keeps the session the cursor was on (the newest then, "fix the flaky test"):
        // the new session lands above it, so the cursor is on the third row of four
        assert!(t.screen().contains("3 of 4"), "{}", t.screen());
    })
    .await
}

/// The refresh replaces the items of the open picker (`sel:update`) instead of opening another:
/// what the user types the moment it opens is neither lost nor reset when the background
/// reconcile lands, and once the search is cleared the new session is in the list.
#[tokio::test]
async fn typing_into_the_resume_picker_survives_the_background_refresh() {
    local(async {
        let mut t = Term::build(json!([]), json!({}), json!({}), 100, 24, write_two_sessions).await;
        let end = Instant::now() + Duration::from_secs(10);
        while eval::<i64>(&t.vt.host, "return select(2, mare.store.index_read({ scope = 'all' }))").await < 2 {
            assert!(Instant::now() < end, "the startup reconcile never indexed the sessions");
            t.step().await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let dir = t._env.home.path().join("state/sessions").join(mare_store::cwd_slug(&t._env.cwd));
        let lines = [
            json!({ "type": "session", "version": 2, "id": "sc", "cwd": t._env.cwd }),
            json!({ "type": "message", "id": "sc-1", "parent": null,
                "message": { "role": "user", "content": [{ "type": "text", "text": "write the changelog" }] } }),
        ];
        std::fs::write(
            dir.join("2026-01-03T00-00-00_ccc.jsonl"),
            lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
        )
        .unwrap();
        t.submit("/resume").await;
        // typed the moment the picker is open: the refresh lands around these keys
        t.until("the picker", |s| s.contains("Resume session")).await;
        t.vt.type_str("flaky");
        t.until("the picker narrowed to the typed search", |s| {
            s.contains("fix the flaky test") && !s.contains("refactor the parser")
        })
        .await;
        // let the refresh land, then clear the search: the session found meanwhile is listed
        let end = Instant::now() + Duration::from_secs(10);
        while eval::<i64>(&t.vt.host, "return select(2, mare.store.index_read({ scope = 'all' }))").await < 3 {
            assert!(Instant::now() < end, "the reconcile never indexed the new session");
            t.step().await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        t.step().await;
        assert!(t.screen().contains("flaky") && !t.screen().contains("refactor the parser"), "{}", t.screen());
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the whole list with the new session", |s| {
            s.contains("write the changelog") && s.contains("refactor the parser")
        })
        .await;
    })
    .await
}

/// An index of an older schema is set aside and rebuilt from the session files; the user sees
/// one notice at startup, and the rows are back.
#[tokio::test]
async fn a_schema_change_rebuilds_the_index_and_says_so_once() {
    local(async {
        let mut t = Term::build(json!([]), json!({}), json!({}), 100, 24, |env| {
            write_two_sessions(env);
            let c = rusqlite::Connection::open(env.home.path().join("state/sessions/index.sqlite")).unwrap();
            c.execute_batch("CREATE TABLE sessions (id, cost_usd, branch_count); PRAGMA user_version = 1;").unwrap();
        })
        .await;
        t.until("the notice", |s| s.contains("session index rebuilt (schema version 1")).await;
        // handed out once: the picker's own reconcile has nothing more to say
        t.submit("/resume").await;
        t.until("the picker", |s| s.contains("refactor the parser") && s.contains("fix the flaky test")).await;
        assert_eq!(eval::<Option<String>>(&t.vt.host, "return mare.store.index_notice()").await, None);
    })
    .await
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
        t.until("the badge and the notice", |s| s.contains("read-only view") && s.contains("/fork")).await;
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
        let mut vt = Vt::new(opts, 80, 24).await.unwrap();
        vt.type_str("after cancel");
        let mut parser = vt100::Parser::new(nz(24), nz(80), 2000);
        pump_until(&mut vt, &mut parser, "resume picker did not open", |_, s| s.contains("Resume session")).await;
        vt.key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "startup did not finish", |vt, _| !vt.starting()).await;
        assert!(!parser.screen().contents().contains("Startup blocked"), "{}", parser.screen().contents());
        vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        pump_until(&mut vt, &mut parser, "the prompt never ran", |vt, _| vt.turns_ended() > 0).await;
        global(&vt.host, "AG", vt.host.service_table("agent").unwrap());
        let messages: String = eval(&vt.host, "return mare.json.encode(AG:messages(nil))").await;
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
        let mut vt = Vt::new(opts, 80, 24).await.unwrap();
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

async fn crate_resume_error(vt: &Vt) -> Option<String> {
    global(&vt.host, "SS", vt.host.service_table("session").unwrap());
    eval::<Option<String>>(&vt.host, "return SS:info(nil).resume_error").await
}

/// A blocked startup never traps the input: slash commands still run, prompts are refused (the
/// text stays, the notice says what failed and how to fix it), and a `/new` that fixes what
/// blocked it (here `-c` with nothing to continue) sends nothing on its own (pi).
#[tokio::test]
async fn blocked_startup_runs_slash_commands_and_new_unblocks_it() {
    local(async {
        let env = TestEnv::new().await;
        let mut opts = env.host().faux(json!([])).args(json!({ "continue": true })).opts;
        opts.mode = Mode::Tui;
        let mut vt = Vt::new(opts, 80, 24).await.unwrap();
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
        global(&vt.host, "AG", vt.host.service_table("agent").unwrap());
        let messages: String = eval(&vt.host, "return mare.json.encode(AG:messages(nil))").await;
        assert!(messages.contains("after new") && !messages.contains("refused prompt"), "{messages}");
        vt.host.shutdown().await;
    })
    .await
}

/// Ctrl+S (steer) and Alt+Enter (follow-up) send a prompt to the agent, but a slash command or a
/// `!cmd` is no message for the model: it runs as Enter runs it.
#[cfg(unix)]
#[tokio::test]
async fn ctrl_s_and_alt_enter_run_commands_and_shell_lines_like_enter() {
    local(async {
        let mut t = Term::new(json!([]), 100, 40).await;
        t.vt.type_str("!echo steered-$((40+2))");
        t.ctrl('s');
        t.until("the shell output", |s| s.contains("steered-42")).await;
        t.vt.type_str("/hotkeys");
        t.key(KeyCode::Enter, Modifiers::ALT);
        t.until("the /hotkeys overlay", |s| s.contains("Input editor")).await;
        assert_eq!(t.vt.turns_ended(), 0, "nothing went to the model");
        global(&t.vt.host, "AG", t.vt.host.service_table("agent").unwrap());
        let messages: String = eval(&t.vt.host, "return mare.json.encode(AG:messages(nil))").await;
        assert!(!messages.contains("/hotkeys") && !messages.contains("!echo"), "{messages}");
        assert!(messages.contains("steered-42"), "the !cmd output is context: {messages}");
    })
    .await
}

/// SPEC §6.8 `!` shell mode: `!` on an empty input becomes the prompt (never shown twice), a
/// `/path` after it opens no command menu, Backspace on the empty line leaves the mode.
#[tokio::test]
async fn bang_on_an_empty_input_turns_the_prompt_into_shell_mode() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.type_str("!");
        t.until("the shell prompt", |s| s.contains("! Shell command")).await;
        t.vt.type_str("/bin/ls");
        t.step().await;
        let s = t.screen();
        assert!(s.contains("! /bin/ls") && !s.contains("!/bin") && !s.contains("/compact"), "{s}");
        assert_eq!(t.vt.editor_text(), "!/bin/ls");
        while t.vt.editor_text().len() > 1 {
            t.key(KeyCode::Backspace, Modifiers::NONE);
        }
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.until("the normal prompt", |s| s.contains("Ask mare")).await;
        assert_eq!(t.vt.editor_text(), "");
    })
    .await
}

/// SPEC §6.8: dropped image files (pasted as escaped paths, several at once) become `[Image #N]`
/// attachments that go out with the prompt; other dropped paths stay text.
#[tokio::test]
async fn dropped_image_paths_become_image_attachments() {
    // 1×1 transparent PNG
    const PNG: [u8; 67] = [
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00,
        0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d,
        0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    local(async {
        let mut t = Term::new(json!([{ "text": "seen" }]), 80, 24).await;
        let cwd = t._env.cwd.clone();
        std::fs::write(cwd.join("my shot.png"), PNG).unwrap();
        std::fs::write(cwd.join("b.png"), PNG).unwrap();
        let a = cwd.join("my shot.png").display().to_string().replace(' ', "\\ ");
        let b = cwd.join("b.png").display().to_string();
        t.vt.paste(&format!("{a} '{b}' "));
        assert_eq!(t.vt.editor_text(), "[Image #1] [Image #2]");
        t.vt.paste(" /no/such/file.png");
        assert_eq!(t.vt.editor_text(), "[Image #1] [Image #2] /no/such/file.png", "not a file: text");
        tokio::time::sleep(Duration::from_millis(200)).await; // past the stray-Enter paste guard
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        global(&t.vt.host, "AG", t.vt.host.service_table("agent").unwrap());
        let n: i64 = eval(
            &t.vt.host,
            "local n = 0; for _, m in ipairs(AG:messages(nil)) do for _, b in ipairs(type(m.content) == 'table' and m.content or {}) do if b.type == 'image' then n = n + 1 end end end; return n",
        )
        .await;
        assert_eq!(n, 2, "both images went out with the prompt");
    })
    .await
}

/// Sub-agent approvals waiting behind the open one show as one line at the bottom
/// (`agent/approval-queue`; Codex `pending_thread_approvals.rs`): the oldest and how many more;
/// gone once nobody waits.
#[tokio::test]
async fn waiting_child_approvals_show_one_line_at_the_bottom() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        let pending = json!({ "pending": [{ "label": "explorer", "run_id": "2" }, { "agent_id": "agent-5" }] });
        t.vt.host.emit_json("agent/approval-queue", pending).await;
        t.until("the queue line", |s| s.contains("! approval needed: explorer · run 2 (+1)")).await;
        t.vt.host.emit_json("agent/approval-queue", json!({ "pending": [] })).await;
        t.until("the line to go", |s| !s.contains("approval needed")).await;
    })
    .await
}

/// A key binding written as a coroutine of its own (`coroutine.wrap(function() … end)()`) can
/// wait on a dialog: the async wait passes through the inner coroutine (it used to end there —
/// the dialog opened, but its answer went nowhere).
#[tokio::test]
async fn a_key_binding_can_wait_on_a_dialog_from_a_nested_coroutine() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        exec(
            &t.vt.host,
            r#"mare.keymap.set("editor", "<C-x>", function()
                 coroutine.wrap(function()
                   local ok = mare.ui.confirm("Nested?")
                   mare.task.sleep(1)
                   mare.g.nested = ok and "yes" or "no"
                 end)()
               end)"#,
        )
        .await;
        t.step().await;
        t.ctrl('x');
        t.until("the dialog", |s| s.contains("Nested?")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.until("the dialog to close", |s| !s.contains("Nested?")).await;
        let end = Instant::now() + WAIT;
        loop {
            t.step().await;
            if eval::<Option<String>>(&t.vt.host, "return mare.g.nested").await.as_deref() == Some("yes") {
                break;
            }
            assert!(Instant::now() < end, "the answer never reached the binding");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
}

/// A 4×4 PNG (what `mare_tui::image`'s byte snapshots use).
const TINY_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 4, 0, 0, 0, 4, 8, 6, 0, 0, 0, 169, 241, 158,
    126, 0, 0, 0, 79, 73, 68, 65, 84, 120, 1, 1, 68, 0, 187, 255, 0, 0, 0, 128, 255, 60, 0, 128, 255, 120, 0, 128, 255,
    180, 0, 128, 255, 0, 0, 60, 128, 255, 60, 60, 128, 255, 120, 60, 128, 255, 180, 60, 128, 255, 0, 0, 120, 128, 255,
    60, 120, 128, 255, 120, 120, 128, 255, 180, 120, 128, 255, 0, 0, 180, 128, 255, 60, 180, 128, 255, 120, 180, 128,
    255, 180, 180, 128, 255, 57, 200, 35, 49, 117, 219, 213, 104, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

/// Rows of the screen between the line `from` and the line `to` (exclusive).
fn rows_between(screen: &str, from: &str, to: &str) -> Vec<String> {
    let lines: Vec<&str> = screen.lines().map(str::trim_end).collect();
    let a = lines.iter().position(|l| l.ends_with(from)).unwrap_or_else(|| panic!("no {from:?}:\n{screen}"));
    let b = lines.iter().position(|l| l.ends_with(to)).unwrap_or_else(|| panic!("no {to:?}:\n{screen}"));
    lines[a + 1..b].iter().map(|l| l.trim().to_string()).collect()
}

/// SPEC §6.5.1 / §8: a Markdown image in an answer takes its rows in the layout (Kitty: the
/// sequence rides on the last row, the screen text stays blank), and without a protocol it is
/// one dim text line. The picture is prepared on the preprocessing queue (SPEC §6.7), not in the
/// frame: it still arrives, and the finished answer isn't committed with its placeholder.
#[tokio::test]
async fn an_answer_image_takes_its_rows_or_shows_a_placeholder() {
    local(async {
        let dir = tempfile::tempdir().unwrap();
        let pic = dir.path().join("pic.png");
        std::fs::write(&pic, TINY_PNG).unwrap();
        // forward slashes: in Markdown `\.` is an escape, so a raw Windows path would lose its
        // backslashes (Windows accepts `/` in paths)
        let md = format!("before\n\n![pic]({})\n\nafter", pic.display().to_string().replace('\\', "/"));

        // no protocol: a one-line placeholder in its place
        let mut t = Term::new(json!([{ "text": md.clone() }]), 60, 20).await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        t.submit("img").await;
        t.idle().await;
        assert_eq!(rows_between(&t.screen(), "before", "after"), ["", "[image: pic.png]", ""]);
        drop(t);

        // Kitty with 2×2-pixel cells: the 4×4 picture takes 2 rows; the sequence is written
        let mut t = Term::new(json!([{ "text": md }]), 60, 20).await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::Kitty);
        mare_tui::image::set_cell_px(2, 2);
        t.vt.output();
        t.ended = t.vt.turns_ended();
        t.vt.type_str("img");
        t.key(KeyCode::Enter, Modifiers::NONE);
        // the picture is prepared off the UI thread (SPEC §6.7): until it's ready its 2 rows are
        // reserved, so every frame has the same layout — nothing jumps when it arrives
        let mut bytes = Vec::new();
        let end = Instant::now() + WAIT;
        let placed = "\x1b_Ga=T,f=100,q=2,C=1,c=2,r=2,";
        loop {
            t.vt.frame().await;
            let out = t.vt.output();
            bytes.extend_from_slice(&out);
            t.parser.process(&out);
            let screen = t.screen();
            if screen.lines().any(|l| l.trim_end().ends_with("before"))
                && screen.lines().any(|l| l.trim_end().ends_with("after"))
            {
                assert_eq!(rows_between(&screen, "before", "after"), ["", "", "", ""], "the same rows in every frame");
            }
            let ended = t.vt.turns_ended() > t.ended && !t.vt.busy();
            if ended && screen.contains("after") && String::from_utf8_lossy(&bytes).contains(placed) {
                break;
            }
            assert!(Instant::now() < end, "turn never ended or the picture never arrived; screen:\n{screen}");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let screen = t.screen();
        assert_eq!(rows_between(&screen, "before", "after"), ["", "", "", ""], "blank, 2 image rows, blank");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("\x1b_Ga=T,f=100,q=2,C=1,c=2,r=2,"), "kitty placement written");
        assert!(!screen.contains("[image:"), "no text fallback:\n{screen}");
        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        mare_tui::image::set_cell_px(9, 18);
    })
    .await
}

/// SPEC §6.5.1 / §6.7: a picture that takes a while to prepare has its final rows reserved from
/// the first frame (read from the file header): the text around it never moves, and it's drawn
/// in place when ready (pi `image.ts:98-111`, jcode `ui_inline_image.rs:990-997`).
#[tokio::test]
async fn a_slow_picture_keeps_its_rows_while_it_is_prepared() {
    local(async {
        let dir = tempfile::tempdir().unwrap();
        let pic = dir.path().join("big.png");
        // noise doesn't compress: decoding and scaling it takes a while
        let mut x: u32 = 0x9e37_79b9;
        let img = image::RgbImage::from_fn(1200, 1200, |_, _| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let [a, b, c, _] = x.to_le_bytes();
            image::Rgb([a, b, c])
        });
        img.save(&pic).unwrap();
        let md = format!("before\n\n![big]({})\n\nafter", pic.display().to_string().replace('\\', "/"));
        let mut t = Term::new(json!([{ "text": md }]), 60, 45).await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::Kitty);
        mare_tui::image::set_cell_px(8, 16);
        t.vt.output();
        t.ended = t.vt.turns_ended();
        t.vt.type_str("img");
        t.key(KeyCode::Enter, Modifiers::NONE);
        let mut bytes = Vec::new();
        let (mut rows, mut reserved_seen) = (None::<Vec<String>>, false);
        let end = Instant::now() + WAIT;
        loop {
            // the startup notice card would cover the answer
            t.vt.dismiss_notices();
            t.vt.frame().await;
            let out = t.vt.output();
            bytes.extend_from_slice(&out);
            t.parser.process(&out);
            let screen = t.screen();
            assert!(!screen.contains("[image:"), "no text placeholder while waiting:\n{screen}");
            let placed = String::from_utf8_lossy(&bytes).contains("\x1b_Ga=T,f=100");
            let has = |w: &str| screen.lines().any(|l| l.trim_end().ends_with(w));
            if has("before") && has("after") {
                let now = rows_between(&screen, "before", "after");
                assert!(now.iter().all(String::is_empty), "{screen}");
                match &rows {
                    Some(r) => assert_eq!(r, &now, "the rows never change:\n{screen}"),
                    None => rows = Some(now),
                }
                reserved_seen |= !placed;
            }
            if placed && t.vt.turns_ended() > t.ended && !t.vt.busy() && rows.is_some() {
                break;
            }
            assert!(Instant::now() < end, "the picture never arrived; screen:\n{screen}");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(reserved_seen, "a frame drew the reserved rows before the picture was ready");
        // 16 rows at most (Markdown images), blank lines around it
        assert_eq!(rows.unwrap().len(), 16 + 2);
        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        mare_tui::image::set_cell_px(9, 18);
    })
    .await
}

/// SPEC §6.5.1: an answer with more pictures than the encode cache holds (they keep evicting
/// each other, so they're never all ready at once) still moves to the scrollback once it has
/// waited the limit — the pictures not ready then are text lines.
#[tokio::test]
async fn an_answer_with_more_pictures_than_the_cache_is_committed() {
    local(async {
        let dir = tempfile::tempdir().unwrap();
        let mut md = String::from("before\n\n");
        for n in 0..40 {
            let pic = dir.path().join(format!("p{n}.png"));
            // a picture of its own: the same PNG with a different tail after IEND
            let mut png = TINY_PNG.to_vec();
            png.extend_from_slice(format!("pic-{n}").as_bytes());
            std::fs::write(&pic, png).unwrap();
            md += &["![p](", &pic.display().to_string().replace('\\', "/"), ")\n\n"].concat();
        }
        md.push_str("after");
        let mut t = Term::new(json!([{ "text": md }]), 60, 20).await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::Kitty);
        mare_tui::image::set_cell_px(2, 2);
        mare_tui::image_hold::set_wait_limit(Duration::from_millis(300));
        t.submit("img").await;
        t.until_vt("the answer reaches the scrollback", |t| {
            t.vt.turns_ended() > t.ended && !t.vt.busy() && t.vt.live_blocks() == 0
        })
        .await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        mare_tui::image::set_cell_px(9, 18);
    })
    .await
}

/// SPEC §3.6 part five (Claude Code, Kimi `restoreInput`): a prompt a hook refuses is "not sent:
/// <reason>" in the transcript, is not added to the conversation, and its text goes back into the
/// input box — in front of what was typed since.
#[tokio::test]
async fn a_refused_prompt_goes_back_into_the_input_box() {
    local(async {
        let mut t = Term::new(json!([{ "text": "answered" }]), 90, 30).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare._veto = true
               C:on("request/ready", function()
                 if mare._veto then return { decision = "deny", reason = "held by the test hook" } end
               end)"#,
        )
        .await;
        t.submit("please refactor").await;
        t.idle().await;
        t.until("the refusal", |s| s.contains("not sent: held by the test hook")).await;
        assert_eq!(t.vt.editor_text(), "please refactor");
        let messages: String = eval(&t.vt.host, "return mare.json.encode(A:messages(nil))").await;
        assert!(!messages.contains("please refactor"), "a refused prompt is not in the conversation: {messages}");
        // typed meanwhile: the refused text goes in front of it
        t.key(KeyCode::Char('c'), Modifiers::CONTROL);
        t.ended = t.vt.turns_ended();
        exec(&t.vt.host, r#"A:prompt(nil, "from a plugin")"#).await;
        t.vt.type_str("new draft");
        t.idle().await;
        assert_eq!(t.vt.editor_text(), "from a plugin\n\nnew draft");
        exec(&t.vt.host, "mare._veto = false").await;
        t.key(KeyCode::Char('c'), Modifiers::CONTROL);
        t.submit("please refactor").await;
        t.idle().await;
        t.until("the answer", |s| s.contains("answered")).await;
    })
    .await
}

/// SPEC §3.6 part five (Claude Code's hook errors): a handler that fails during a turn is shown
/// under that turn's prompt as one short line, every turn, with no notice card and no traceback;
/// outside a turn it is the one-line notice.
#[tokio::test]
async fn a_failing_hook_is_shown_under_each_prompt() {
    local(async {
        let mut t = Term::new(json!([{ "text": "one" }, { "text": "two" }]), 90, 30).await;
        expose(&t.vt.host);
        exec(&t.vt.host, r#"C:on("agent/start", function() error("hook boom") end)"#).await;
        for prompt in ["first", "second"] {
            t.submit(prompt).await;
            t.idle().await;
        }
        t.until("two inline lines", |s| s.matches("hook `agent/start` failed: ").count() == 2).await;
        let screen = t.screen();
        assert!(screen.contains("⎿  plugin `") && screen.contains("hook boom"), "{screen}");
        assert!(!screen.contains("see /plugins") && !screen.contains("traceback"), "no card, no traceback:\n{screen}");
        exec(&t.vt.host, r#"C:on("probe/idle", function() error("idle boom") end)"#).await;
        t.vt.host.kernel.emit("probe/idle", mlua::MultiValue::new()).await;
        t.until("the notice outside a turn", |s| s.contains("idle boom") && s.contains("see /plugins")).await;
    })
    .await
}

/// `mare.ui.select{on_open=…}` (W4): `sel:update(items)` replaces the open select's items in
/// place — the search text, the searching state and the highlighted item (by id) stay — and the
/// answer is an index into the latest items. A search given up front opens in searching mode:
/// the first Esc clears it, the second closes the select.
#[tokio::test]
async fn an_open_select_updates_its_items_in_place() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"C:spawn(function()
                 R = { mare.ui.select({
                   title = "Pick one",
                   items = { { id = "a", label = "alpha" }, { id = "b", label = "beta" }, { id = "c", label = "gamma" } },
                   on_open = function(sel) H = sel end,
                 }) }
               end)"#,
        )
        .await;
        t.until("the select", |s| s.contains("Pick one") && s.contains("gamma")).await;
        // search "a" (every item matches), then move to beta
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.vt.type_str("a");
        t.key(KeyCode::Down, Modifiers::NONE);
        t.step().await;
        exec(
            &t.vt.host,
            r#"OPEN = H:update({ { id = "n", label = "a new one" }, { id = "c", label = "gamma" }, { id = "b", label = "beta (renamed)" } })"#,
        )
        .await;
        t.until("the new items", |s| s.contains("a new one") && s.contains("beta (renamed)")).await;
        assert!(!t.screen().contains("alpha"), "{}", t.screen());
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the select closed", |s| !s.contains("Pick one")).await;
        let answer: (Option<i64>, bool, bool) = eval(&t.vt.host, "return R and R[1], OPEN, H:update({ 'x' })").await;
        assert_eq!(answer, (Some(3), true, false), "beta (renamed) is the 3rd new item; closed: no update");

        // a search given up front: Esc clears it first
        exec(
            &t.vt.host,
            r#"R2 = nil
               C:spawn(function() R2 = { mare.ui.select({ title = "Prefilled", items = { "one", "two" }, filter = "tw" }) } end)"#,
        )
        .await;
        t.until("the prefilled select", |s| s.contains("Prefilled") && s.contains("two") && !s.contains("one")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the cleared search", |s| s.contains("Prefilled") && s.contains("one")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("closed", |s| !s.contains("Prefilled")).await;
        assert!(eval::<bool>(&t.vt.host, "return R2 ~= nil and R2[1] == nil").await);
    })
    .await
}
