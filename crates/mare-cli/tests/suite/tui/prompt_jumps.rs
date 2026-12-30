//! Prompt jumps in fullscreen (`<C-Up>`/`<C-Down>`, `<C-S-Up>`/`<C-S-Down>`) and in the Ctrl+T
//! transcript overlay (`<Left>`/`h`/`<C-Up>`, `<Right>`/`l`/`<C-Down>`). Stops are `user` blocks
//! only; assistant and tool blocks are skipped, and either end stays put.

use super::*;

const PROMPT_FIXTURE: &str = r#"
    local U = mare.ui
    local function add(kind, lines)
        local nodes = {}
        for i, text in ipairs(lines) do nodes[i] = U.Line(text) end
        U.finish(U.push(kind, { node = U.Lines(nodes) }))
    end
    local function fill(tag, n)
        local lines = {}
        for i = 1, n do lines[i] = ("%s-%02d"):format(tag, i) end
        return lines
    end
    add("user", { "question-1" })
    add("assistant", fill("answer-1", 10))
    add("tool", fill("tool-1", 10))
    add("user", { "question-2" })
    add("assistant", fill("answer-2", 18))
"#;

async fn fullscreen_prompts() -> Term {
    let mut t = Term::fullscreen(json!([]), 80, 16).await;
    t.vt.dismiss_notices();
    exec(&t.vt.host, PROMPT_FIXTURE).await;
    t.step().await;
    t
}

fn first_row(t: &Term) -> String {
    let line = t.screen().lines().next().unwrap_or_default().to_string();
    line.strip_suffix('┃').unwrap_or(&line).trim().to_string()
}

/// Ported from Kimi `apps/kimi-code/test/tui/transcript-message-jumps.test.ts:196`, adapted to
/// prompts only (assistant and tool blocks are skipped, either end stays put).
#[tokio::test]
async fn fullscreen_prompt_jumps_stop_at_user_blocks_and_stay_put_at_ends() {
    local(async {
        let mut t = fullscreen_prompts().await;
        assert!(!t.vt.fullscreen_scrolled_up(), "starts following the bottom");
        assert!(t.screen().contains("answer-2-18"), "{}", t.screen());

        let mut tops = Vec::new();
        let mut following = Vec::new();
        for (code, mods) in [
            (KeyCode::Up, Modifiers::CONTROL),
            (KeyCode::Up, Modifiers::CONTROL | Modifiers::SHIFT),
            (KeyCode::Up, Modifiers::CONTROL),
            (KeyCode::Up, Modifiers::CONTROL),
            (KeyCode::Down, Modifiers::CONTROL | Modifiers::SHIFT),
            (KeyCode::Down, Modifiers::CONTROL),
            (KeyCode::Down, Modifiers::CONTROL),
        ] {
            t.key(code, mods);
            t.step().await;
            tops.push(first_row(&t));
            following.push(!t.vt.fullscreen_scrolled_up());
        }
        assert_eq!(tops[0], "question-2", "prev #1 lands on prompt 2:\n{}", t.screen());
        assert_eq!(tops[1], "question-1", "prev #2 skips tool/assistant and lands on prompt 1");
        assert_eq!(tops[2], "question-1", "prev #3 stays put at top");
        assert_eq!(tops[3], "question-1", "prev #4 stays put at top");
        assert_eq!(tops[4], "question-2", "next #1 lands on prompt 2");
        assert!(following[5], "next #2 past the last prompt follows bottom again");
        assert!(following[6], "next #3 stays put at bottom");
        assert!(!following[0] && !following[1] && !following[4]);
    })
    .await;
}

/// Ported from Kimi `apps/kimi-code/test/tui/transcript-message-jumps.test.ts:222`: jumping
/// between prompts leaves the editor draft and cursor untouched.
#[tokio::test]
async fn fullscreen_prompt_jumps_keep_editor_draft_and_cursor() {
    local(async {
        let mut t = fullscreen_prompts().await;
        t.vt.type_str("draft");
        t.key(KeyCode::Left, Modifiers::NONE);
        t.key(KeyCode::Left, Modifiers::NONE);
        t.step().await;
        let caret = t.parser.screen().cursor_position();

        t.key(KeyCode::Up, Modifiers::CONTROL);
        t.step().await;
        assert_eq!(first_row(&t), "question-2", "{}", t.screen());
        assert_eq!(t.vt.editor_text(), "draft");
        assert_eq!(t.parser.screen().cursor_position(), caret);

        t.key(KeyCode::Down, Modifiers::CONTROL);
        t.step().await;
        assert!(!t.vt.fullscreen_scrolled_up());
        assert_eq!(t.vt.editor_text(), "draft");
        assert_eq!(t.parser.screen().cursor_position(), caret);
    })
    .await;
}

/// The Ctrl+T transcript overlay supports the same prompt-only jumps on `<Left>`/`h`/`<C-Up>` and
/// `<Right>`/`l`/`<C-Down>`, staying put at both ends.
#[tokio::test]
async fn overlay_prompt_jumps_step_between_user_blocks() {
    local(async {
        let mut t = fullscreen_prompts().await;
        t.key(KeyCode::Char('t'), Modifiers::CONTROL);
        t.until("overlay open", |s| s.contains("answer-2-18")).await;

        let body_top = |t: &Term| t.screen().lines().nth(1).unwrap_or_default().trim().to_string();

        t.key(KeyCode::Left, Modifiers::NONE);
        t.step().await;
        assert_eq!(body_top(&t), "question-2", "<Left> lands on prompt 2:\n{}", t.screen());

        t.key(KeyCode::Char('h'), Modifiers::NONE);
        t.step().await;
        assert_eq!(body_top(&t), "question-1", "h lands on prompt 1:\n{}", t.screen());

        t.key(KeyCode::Up, Modifiers::CONTROL);
        t.step().await;
        assert_eq!(body_top(&t), "question-1", "<C-Up> stays put at top");

        t.key(KeyCode::Char('l'), Modifiers::NONE);
        t.step().await;
        assert_eq!(body_top(&t), "question-2", "l moves to prompt 2:\n{}", t.screen());

        t.key(KeyCode::Right, Modifiers::NONE);
        t.step().await;
        assert!(t.screen().contains("answer-2-18"), "<Right> reaches the bottom:\n{}", t.screen());

        t.key(KeyCode::Down, Modifiers::CONTROL);
        t.step().await;
        assert!(t.screen().contains("answer-2-18"), "<C-Down> stays put at bottom");
    })
    .await;
}

/// In inline mode, `transcript.prev_prompt` and `transcript.next_prompt` decline so the keys fall
/// through along the binding chain instead of being swallowed.
#[tokio::test]
async fn prompt_jumps_decline_inline() {
    local(async {
        let mut t = Term::new(json!([]), 80, 16).await;
        assert!(!t.vt.is_fullscreen());
        exec(
            &t.vt.host,
            r#"
            FALLTHROUGH = {}
            mare.keymap.set("text", "<C-Up>", function() FALLTHROUGH[#FALLTHROUGH + 1] = "prev" end, { desc = "prev" })
            mare.keymap.set("text", "<C-Down>", function() FALLTHROUGH[#FALLTHROUGH + 1] = "next" end, { desc = "next" })
        "#,
        )
        .await;
        t.key(KeyCode::Up, Modifiers::CONTROL);
        t.key(KeyCode::Down, Modifiers::CONTROL);
        t.step().await;
        let seen: Vec<String> = eval(&t.vt.host, "return FALLTHROUGH").await;
        assert_eq!(seen, vec!["prev", "next"]);
    })
    .await;
}
