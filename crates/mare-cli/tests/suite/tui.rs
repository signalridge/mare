//! SPEC §8 TUI e2e, main layer: the real app in-process (`mare_cli::testkit`), its frames fed into
//! a virtual terminal (vt100; Codex `tui/src/test_backend.rs` VT100Backend, pi
//! `packages/tui/test/virtual-terminal.ts`). Offline model (`provider-faux`); assertions and
//! snapshots are on screen text, never raw bytes.

use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use mare_cli::testkit::Vt;
use mare_shared::ui::Mode;
use serde_json::{Value, json};

use crate::common::*;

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
        let end = Instant::now() + Duration::from_secs(10);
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

    fn key(&mut self, code: KeyCode, m: KeyModifiers) {
        self.vt.key(KeyEvent::new(code, m));
    }

    /// Type `text`, press Enter, and remember how many turns had ended (for [`Self::idle`]).
    async fn submit(&mut self, text: &str) {
        self.ended = self.vt.turns_ended();
        self.vt.type_str(text);
        self.key(KeyCode::Enter, KeyModifiers::NONE);
        self.step().await;
    }

    async fn resize(&mut self, w: u16, h: u16) {
        self.parser.screen_mut().set_size(nz(h), nz(w));
        self.vt.resize(w, h);
        self.step().await;
    }

    /// Wait until the turn started by the last [`Self::submit`] has ended, then draw.
    async fn idle(&mut self) {
        let end = Instant::now() + Duration::from_secs(10);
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

/// `/private/var/folders/…`, `/var/folders/…`, `/tmp/…` (possibly truncated with `…`) → `<tmp>`,
/// and the padding / title-border fill after it collapsed (temp paths differ per platform).
fn mask_tmp(l: &str) -> String {
    let mut out = String::new();
    let mut rest = l;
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
        t.key(KeyCode::Enter, KeyModifiers::NONE);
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
        t.until("streaming to start", |s| s.contains("alpha bravo") && s.matches("alpha").count() >= 2).await;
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
        t.key(KeyCode::Char('t'), KeyModifiers::CONTROL);
        t.until("the transcript", |s| s.contains("needle in the haystack") && s.contains("find it")).await;
        // `/` search inside the overlay
        t.key(KeyCode::Char('/'), KeyModifiers::NONE);
        t.vt.type_str("needle");
        t.key(KeyCode::Enter, KeyModifiers::NONE);
        t.until("a match count", |s| s.contains("/needle  1 of")).await;
        insta::assert_snapshot!("transcript_search", t.snap().await);
        // Esc clears the search, a second Esc closes the overlay
        t.key(KeyCode::Esc, KeyModifiers::NONE);
        t.key(KeyCode::Esc, KeyModifiers::NONE);
        t.until("the main screen", |s| s.contains('╰')).await;
    })
    .await
}

#[tokio::test]
async fn the_key_menu_lists_keys() {
    local(async {
        let mut t = Term::new(json!([]), 70, 24).await;
        t.key(KeyCode::Char('?'), KeyModifiers::NONE);
        t.until("the key menu", |s| s.contains("transcript")).await;
        insta::assert_snapshot!("key_menu", t.snap().await);
        t.key(KeyCode::Esc, KeyModifiers::NONE);
        t.until("the menu to close", |s| !s.contains("expanded transcript")).await;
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
        t.until("the approval dialog", |s| s.contains("Allow once")).await;
        insta::assert_snapshot!("approval_dialog", t.snap().await);
        t.key(KeyCode::Enter, KeyModifiers::NONE);
        t.idle().await;
        assert_eq!(std::fs::read_to_string(cwd.join("a.txt")).unwrap(), "A");
        t.submit("write b").await;
        t.until("the second dialog", |s| s.contains("Allow once")).await;
        // move to "Deny": the fourth item, after once / session / remember
        for _ in 0..3 {
            t.key(KeyCode::Down, KeyModifiers::NONE);
        }
        t.step().await;
        t.key(KeyCode::Enter, KeyModifiers::NONE);
        t.idle().await;
        assert!(!cwd.join("b.txt").exists(), "denied write must not run");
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
        t.key(KeyCode::Esc, KeyModifiers::NONE);
        t.until("the overlay to close", |s| s.contains("Ask mare")).await;
    })
    .await
}

/// SE bug 2: Esc Esc rewinds only with an empty input (Codex app_backtrack.rs:150); with a
/// draft it does nothing, and a rewind never puts the old prompt over a draft.
#[tokio::test]
async fn double_esc_never_overwrites_a_draft() {
    local(async {
        let mut t = Term::new(json!([{ "text": "first answer" }, { "text": "second answer" }]), 80, 24).await;
        t.submit("question one").await;
        t.idle().await;
        t.submit("question two").await;
        t.idle().await;
        t.vt.type_str("my draft");
        t.key(KeyCode::Esc, KeyModifiers::NONE);
        t.key(KeyCode::Esc, KeyModifiers::NONE);
        for _ in 0..5 {
            t.step().await;
        }
        assert_eq!(t.vt.editor_text(), "my draft", "a draft is never replaced");
        // emptied, Esc Esc rewinds: the last prompt comes back to the input
        t.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "");
        t.key(KeyCode::Esc, KeyModifiers::NONE);
        t.key(KeyCode::Esc, KeyModifiers::NONE);
        let end = Instant::now() + Duration::from_secs(5);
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
        t.key(KeyCode::Up, KeyModifiers::NONE);
        t.until("wrapped past the heading", |s| s.contains("3 of 3")).await;
        t.key(KeyCode::Down, KeyModifiers::NONE);
        t.until("over the heading again", |s| s.contains("2 of 3")).await;
        t.key(KeyCode::Char('k'), KeyModifiers::NONE);
        t.until("k stops at the first session", |s| s.contains("2 of 3")).await;
        t.key(KeyCode::Enter, KeyModifiers::NONE);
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
        t.key(KeyCode::Esc, KeyModifiers::NONE);
        t.until("the overlay to close", |s| !s.contains("Trust this folder?")).await;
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
        t.key(KeyCode::Char('o'), KeyModifiers::CONTROL);
        t.until("the transcript", |s| s.contains("Transcript")).await;
        let s = t.screen();
        assert!(s.contains("already in the scrollback"), "the header says why it opened:\n{s}");
        assert!(!s.contains("Tool output: expanded"), "no claim that the scrollback was expanded:\n{s}");
        assert!(s.contains("notes.txt"), "scrolled to the tool call:\n{s}");
        // Esc returns to the main screen
        t.key(KeyCode::Esc, KeyModifiers::NONE);
        t.until("the main screen", |s| s.contains("Ask mare")).await;
    })
    .await
}

/// A user message is a full-width bar in the selection color, with the ❯ prompt.
#[tokio::test]
async fn user_messages_are_a_full_width_bar() {
    local(async {
        let mut t = Term::new(json!([{ "text": "ok" }]), 60, 16).await;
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
            t.key(KeyCode::Down, KeyModifiers::NONE);
        }
        t.step().await;
        let (shown, total) = footer(&t.screen());
        assert_eq!(shown, total, "at the end");
        t.key(KeyCode::Up, KeyModifiers::NONE);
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
        t.key(KeyCode::Up, KeyModifiers::NONE);
        t.key(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(t.vt.editor_text(), "my draft");
        // empty input: Up recalls, and the next Up keeps going back
        t.key(KeyCode::End, KeyModifiers::NONE);
        t.key(KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(t.vt.editor_text(), "");
        t.key(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(t.vt.editor_text(), "second prompt");
        t.key(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(t.vt.editor_text(), "first prompt");
        t.key(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(t.vt.editor_text(), "second prompt");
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
        t.key(KeyCode::Enter, KeyModifiers::NONE);
        t.idle().await;
        let h = t.history();
        assert!(h.contains("alpha 14") && h.contains("beta 14"), "{h}");
        assert!(!h.contains("[Pasted text"), "{h}");
    })
    .await
}
