//! Approval dialogs, exit confirmation, notification cards and Lua-driven selects.

use super::*;

#[tokio::test]
async fn select_distinguishes_an_empty_list_from_a_filter_miss() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        exec(&t.vt.host, r#"mare.task.spawn(function() mare.ui.select({ title = 'Empty list', items = {} }) end)"#).await;
        t.until("empty select", |s| s.contains("Empty list")).await;
        assert!(t.screen().contains("(empty)"), "{}", t.screen());
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("empty select closed", |s| !s.contains("Empty list")).await;
        exec(&t.vt.host, r#"mare.task.spawn(function() mare.ui.select({ title = 'Filter miss', items = { 'alpha' }, filter = 'zzz' }) end)"#).await;
        t.until("filtered select", |s| s.contains("Filter miss")).await;
        assert!(t.screen().contains("(no matches)"), "{}", t.screen());
    })
    .await
}

#[tokio::test]
async fn short_select_supports_digits_without_stealing_custom_actions() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        exec(&t.vt.host, r#"mare.task.spawn(function() R = { mare.ui.select({ title = 'Quick choice', allow_search = false, items = { 'one', 'two', 'three' } }) } end)"#).await;
        t.until("quick choice", |s| s.contains("Quick choice")).await;
        t.key(KeyCode::Char('2'), Modifiers::NONE);
        t.step().await;
        assert!(!t.screen().contains("Quick choice"), "2 should select the second item: {}", t.screen());
        assert_eq!(eval::<Option<i64>>(&t.vt.host, "return R and R[1]").await, Some(2));
        exec(&t.vt.host, r#"mare.task.spawn(function() R2 = { mare.ui.select({ title = 'Custom key', allow_search = false, items = { 'one', 'two' }, keys = { { key = '2', label = 'alternate' } } }) } end)"#).await;
        t.until("custom key", |s| s.contains("Custom key")).await;
        t.key(KeyCode::Char('2'), Modifiers::NONE);
        t.until("custom action closed", |s| !s.contains("Custom key")).await;
        assert_eq!(eval::<(i64, Option<String>)>(&t.vt.host, "return R2[1], R2[3]").await, (1, Some("2".into())));
    })
    .await
}

#[tokio::test]
async fn select_preview_can_be_hidden_and_shown_again() {
    local(async {
        let mut t = Term::new(json!([]), 120, 24).await;
        exec(&t.vt.host, r#"mare.task.spawn(function() mare.ui.select({ title = 'Preview choice', items = { { label = 'one', preview = mare.ui.Line('preview details') } } }) end)"#).await;
        t.until("the preview", |s| s.contains("Preview choice") && s.contains("preview details")).await;
        t.ctrl('o');
        t.step().await;
        assert!(!t.screen().contains("preview details"), "Ctrl+O should hide the preview: {}", t.screen());
        t.ctrl('o');
        t.until("the restored preview", |s| s.contains("preview details")).await;
    })
    .await
}

#[tokio::test]
async fn select_tabs_keep_the_active_tab_visible_at_narrow_widths() {
    local(async {
        let mut t = Term::new(json!([]), 42, 20).await;
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function() mare.ui.select({ title = 'Tabs', tab = 5, tabs = {
          { name = 'AlphaLong', items = { 'item' } }, { name = 'BetaLong', items = { 'item' } },
          { name = 'GammaLong', items = { 'item' } }, { name = 'DeltaLong', items = { 'item' } },
          { name = 'EpsilonLong', items = { 'item' } },
        } }) end)"#,
        )
        .await;
        t.until("the tabbed select", |s| s.contains("Tabs") && s.contains("item")).await;
        let screen = t.screen();
        assert!(screen.contains("EpsilonLong") && screen.contains('‹'), "active last tab and overflow: {screen}");
        t.key(KeyCode::Left, Modifiers::NONE);
        t.key(KeyCode::Left, Modifiers::NONE);
        t.step().await;
        let screen = t.screen();
        assert!(
            screen.contains("GammaLong") && screen.contains('‹') && screen.contains('›'),
            "middle tab and overflow: {screen}"
        );
    })
    .await
}

/// Assert the modal displays the full untruncated `Directory: <canonical_cwd>` across any wrapped
/// lines, then collapse those wrapped lines back to `<indent>│ Directory: <tmp> │` so 80-col
/// snapshots stay stable regardless of platform/CI `TMPDIR` length.
fn normalize_modal_directory_line(raw_lines: &mut Vec<String>, canonical_cwd: &str) {
    let Some(dir_idx) = raw_lines.iter().position(|l| l.contains("│ Directory:")) else {
        panic!("approval modal missing `Directory:` line:\n{}", raw_lines.join("\n"));
    };
    let indent = raw_lines[dir_idx].split("│ Directory:").next().unwrap_or("");
    let prefix = format!("{indent}│ ");
    let is_field_or_end = |l: &str| {
        let Some(inner) = l.trim_end().strip_prefix(&prefix).and_then(|s| s.strip_suffix(" │")) else {
            return true;
        };
        let t = inner.trim();
        t.is_empty()
            || [
                "Requester:",
                "Tool:",
                "Path:",
                "Command:",
                "URL:",
                "Read paths:",
                "Write paths:",
                "Network:",
                "Purpose:",
                "Reason:",
                "Sandbox:",
                "Scope:",
                "Maximum grant:",
            ]
            .iter()
            .any(|hdr| t.starts_with(hdr))
    };
    let mut end_idx = dir_idx + 1;
    while end_idx < raw_lines.len() && !is_field_or_end(&raw_lines[end_idx]) {
        end_idx += 1;
    }
    let joined: String = raw_lines[dir_idx..end_idx]
        .iter()
        .map(|l| {
            let s = l.trim_end();
            let s = s.strip_prefix(&prefix).unwrap_or(s);
            s.strip_suffix(" │").unwrap_or(s).trim_end()
        })
        .collect::<Vec<_>>()
        .join("");
    let expected = format!("Directory:{canonical_cwd}");
    let joined_no_space = joined.replace("Directory: ", "Directory:");
    assert!(
        joined_no_space == expected,
        "approval modal must display full untruncated Directory path:\nexpected: {expected}\ngot: {joined}\nscreen:\n{}",
        raw_lines.join("\n")
    );
    raw_lines.splice(dir_idx..end_idx, [format!("{indent}│ Directory: <tmp> │")]);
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
        let cfg =
            json!({ "reduce_motion": true, "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        // Use 28 rows so long CI/macOS/Windows TMPDIR paths wrapping `Directory:` onto 2-3 lines
        // still leave vertical room for the `Responding…` working row below the modal.
        let mut t = Term::with(script, cfg, 80, 28).await;
        let cwd = t._env.cwd.clone();
        t.submit("write a").await;
        t.until("the approval dialog over the running turn", |s| {
            s.contains("Allow once") && s.contains("Enter confirm")
        })
        .await;
        assert!(t.vt.busy(), "the turn is still running under the dialog");
        let canonical_cwd = dunce::canonicalize(&cwd).unwrap().to_string_lossy().into_owned();
        t.vt.dismiss_notices();
        t.step().await;
        let mut raw_lines: Vec<String> = t.screen().lines().map(str::to_string).collect();
        normalize_modal_directory_line(&mut raw_lines, &canonical_cwd);
        insta::assert_snapshot!("approval_dialog", trimmed(&raw_lines.join("\n")));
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
        let messages: String = eval(&t.vt.host, "return mare.json.encode(AG:list_messages().data)").await;
        assert!(messages.contains("denied by the user: use the scratch dir. Do not retry"), "{messages}");
    })
    .await
}

fn create_short_ascii_tempdir(max_len: usize) -> tempfile::TempDir {
    #[cfg(unix)]
    let mut candidates = vec![std::path::PathBuf::from("/tmp")];
    #[cfg(not(unix))]
    let mut candidates = Vec::new();
    #[cfg(windows)]
    {
        if let Some(drive) = std::env::var_os("SystemDrive") {
            let root = format!("{}\\", drive.to_string_lossy().trim_end_matches(['\\', '/']));
            candidates.push(std::path::PathBuf::from(&root).join("t"));
            candidates.push(std::path::PathBuf::from(&root).join("Temp"));
            candidates.push(std::path::PathBuf::from(&root).join("Users").join("Public"));
        }
        if let Some(public) = std::env::var_os("PUBLIC") {
            candidates.push(std::path::PathBuf::from(public));
        }
    }
    candidates.push(std::env::temp_dir());

    let mut tried = Vec::new();
    for base in candidates {
        match tempfile::Builder::new().prefix("m").tempdir_in(&base) {
            Ok(dir) => {
                let canonical = dunce::canonicalize(dir.path()).unwrap_or_else(|_| dir.path().to_path_buf());
                let s = canonical.to_string_lossy();
                if s.is_ascii() && s.len() <= max_len {
                    return dir;
                }
                tried.push(format!("{s} (len={}, ascii={})", s.len(), s.is_ascii()));
            }
            Err(err) => tried.push(format!("{} (err={err})", base.display())),
        }
    }
    panic!("no ASCII temp directory <= {max_len} chars available; tried: {}", tried.join(", "));
}

/// 80×24 coverage for the approval dialog: a short cwd must keep the full modal, preview,
/// `Responding…` row, input box and footer visible simultaneously; a long wrapped cwd (>= 90 chars)
/// must still display the full untruncated Directory path and keep all approval options reachable.
#[tokio::test]
async fn approval_dialog_80x24_layout_and_long_cwd_reachability() {
    local(async {
        let cfg =
            json!({ "reduce_motion": true, "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });

        // 1) Stable short cwd at 80×24: single-line Directory fits all rows including `Responding…`.
        let short_dir = create_short_ascii_tempdir(58);
        let short_cwd = dunce::canonicalize(short_dir.path()).unwrap();
        let short_cwd_str = short_cwd.to_string_lossy().into_owned();
        assert!(
            short_cwd_str.len() <= 58,
            "expected short cwd <= 58 chars for single-line Directory at 80×24, got {} ({short_cwd_str})",
            short_cwd_str.len()
        );
        let mut env_short = TestEnv::new().await;
        env_short.cwd = short_cwd.clone();
        let script_short = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "A" } }] },
            { "text": "wrote a" }
        ]);
        let mut t = Term::in_env(env_short, script_short, cfg.clone(), json!({}), 80, 24).await;
        t.submit("write a").await;
        t.until("80x24 approval dialog", |s| s.contains("Allow once") && s.contains("Enter confirm")).await;
        assert!(t.vt.busy(), "the turn is still running under the 80x24 dialog");
        t.vt.dismiss_notices();
        t.step().await;
        let screen = t.screen();
        let mut raw_lines: Vec<String> = screen.lines().map(str::to_string).collect();
        normalize_modal_directory_line(&mut raw_lines, &short_cwd_str);
        for required in [
            "Allow write?",
            "Requester: Main session",
            "Tool: write",
            "Path: a.txt",
            "Allow once (y)",
            "Allow this exact call for this session (a)",
            "Allow and remember (A)",
            "Deny, and tell the model why (n)",
            "Deny and stop this turn (ctrl+c)",
            "Preview",
            "1 + A",
            "Responding…",
            "Queue a message…",
            "Enter confirm",
        ] {
            assert!(screen.contains(required), "80x24 short-cwd approval dialog missing {required:?}:\n{screen}");
        }
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert_eq!(std::fs::read_to_string(short_cwd.join("a.txt")).ok().as_deref(), Some("A"));
        drop(t);
        drop(short_dir);

        // 2) Long wrapped cwd (>= 90 chars) at 80×24: full untruncated Directory path + all options reachable.
        let mut env_long = TestEnv::new().await;
        let nested = env_long
            .cwd
            .join("very-long-workspace-segment-alpha")
            .join("very-long-workspace-segment-beta")
            .join("deep-subdir");
        std::fs::create_dir_all(&nested).unwrap();
        let long_cwd = dunce::canonicalize(&nested).unwrap();
        let long_cwd_str = long_cwd.to_string_lossy().into_owned();
        assert!(
            long_cwd_str.len() >= 90,
            "expected long cwd >= 90 chars to force multi-line wrap, got {} ({long_cwd_str})",
            long_cwd_str.len()
        );
        env_long.cwd = long_cwd.clone();
        let script_long = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "b.txt", "content": "B" } }] },
            { "text": "wrote b" }
        ]);
        let mut t = Term::in_env(env_long, script_long, cfg, json!({}), 80, 24).await;
        t.submit("write b").await;
        t.until("80x24 long-cwd approval dialog", |s| s.contains("Allow once") && s.contains("1 of 5")).await;
        t.vt.dismiss_notices();
        t.step().await;
        let screen = t.screen();
        let mut raw_lines: Vec<String> = screen.lines().map(str::to_string).collect();
        normalize_modal_directory_line(&mut raw_lines, &long_cwd_str);
        for option in [
            "Allow once (y)",
            "Allow this exact call for this session (a)",
            "Allow and remember (A)",
            "Deny, and tell the model why (n)",
            "Deny and stop this turn (ctrl+c)",
        ] {
            assert!(screen.contains(option), "80x24 long-cwd approval dialog missing option {option:?}:\n{screen}");
        }
        // Navigate down through all 5 options to confirm the last option is reachable, then approve via `y`.
        for expected_pos in ["2 of 5", "3 of 5", "4 of 5", "5 of 5"] {
            t.key(KeyCode::Down, Modifiers::NONE);
            t.step().await;
            assert!(
                t.screen().contains(expected_pos),
                "expected selection to reach {expected_pos} in 80x24 long-cwd modal:\n{}",
                t.screen()
            );
        }
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.idle().await;
        assert_eq!(std::fs::read_to_string(long_cwd.join("b.txt")).ok().as_deref(), Some("B"));
    })
    .await
}

#[path = "dialogs/approval_delay.rs"]
mod approval_delay;
#[path = "dialogs/approvals_and_select.rs"]
mod approvals_and_select;
#[path = "dialogs/questions_and_child.rs"]
mod questions_and_child;
#[path = "dialogs/ui_override.rs"]
mod ui_override;

/// Multiple choices remain in one picker and are returned in item order.
#[tokio::test]
async fn multi_select_toggles_in_place_and_returns_checked_indices() {
    local(async {
        let mut t = Term::new(json!([]), 120, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 R = { mare.ui.select({ title = "PickMany", multi = true, selected = 2,
                   items = { { label = "Group", header = true }, { label = "alpha" },
                             { label = "beta", checked = true }, { label = "disabled", disabled = true, checked = true } } }) }
               end)"#,
        )
        .await;
        t.until("multi select open", |s| s.contains("PickMany") && s.contains("beta")).await;
        let screen = t.screen();
        assert!(screen.contains("[ ] alpha") && screen.contains("[x] beta"), "{screen}");
        assert!(!screen.contains("[ ] Group") && !screen.contains("[ ] disabled"), "{screen}");
        t.key(KeyCode::Char(' '), Modifiers::NONE);
        t.step().await;
        let screen = t.screen();
        assert!(screen.contains("PickMany") && screen.contains("[x] alpha"), "{screen}");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("multi select closed", |s| !s.contains("PickMany")).await;
        let result: (i64, i64, i64, Option<String>, String) =
            eval(&t.vt.host, "return R[1][1], R[1][2], R[2], R[3], R[4]").await;
        assert_eq!(result, (2, 3, 1, None, String::new()));
    })
    .await
}

#[tokio::test]
async fn multi_select_search_space_and_escape_preserve_modal_state() {
    local(async {
        let mut t = Term::new(json!([]), 120, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 R = { mare.ui.select({ title = 'FilteredChoices', multi = true, filter = 'red',
                   items = { 'red apple', 'red berry', 'blue' } }) }
               end)"#,
        )
        .await;
        t.until("filtered choices", |s| s.contains("FilteredChoices") && s.contains("red berry")).await;
        t.key(KeyCode::Char(' '), Modifiers::NONE);
        t.step().await;
        assert!(t.screen().contains("/ red ▏"), "space appends while searching: {}", t.screen());
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.key(KeyCode::PageDown, Modifiers::NONE);
        t.key(KeyCode::Char(' '), Modifiers::NONE);
        t.step().await;
        let screen = t.screen();
        assert!(screen.contains("FilteredChoices") && screen.contains("/ red") && screen.contains("[x] red berry"), "{screen}");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("filtered choices closed", |s| !s.contains("FilteredChoices")).await;
        let result: (i64, String) = eval(&t.vt.host, "return R[1][1], R[4]").await;
        assert_eq!(result, (2, "red".into()));

        exec(&t.vt.host, r#"mare.task.spawn(function() R2 = { mare.ui.select({ title = 'EmptySearch', multi = true, items = { 'one' } }) } end)"#).await;
        t.until("new picker", |s| s.contains("EmptySearch")).await;
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
        assert!(t.screen().contains("EmptySearch"), "first Esc exits search even when empty");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("new picker cancelled", |s| !s.contains("EmptySearch")).await;
        assert!(eval::<bool>(&t.vt.host, "return R2[1] == nil and R2[2] == 'cancelled'").await);
    })
    .await
}

#[tokio::test]
async fn multi_select_honors_space_as_a_key_sequence_continuation() {
    local(async {
        let mut t = Term::new(json!([]), 100, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.keymap.set('select', 'g <Space>', function() SEQUENCE_RAN = true end, { desc = 'sequence test' })
               mare.task.spawn(function() mare.ui.select({ title = 'Sequence', multi = true, items = { 'one' } }) end)"#,
        )
        .await;
        t.until("multi select", |s| s.contains("Sequence") && s.contains("[ ] one")).await;
        t.key(KeyCode::Char('g'), Modifiers::NONE);
        t.key(KeyCode::Char(' '), Modifiers::NONE);
        t.step().await;
        assert!(eval::<bool>(&t.vt.host, "return SEQUENCE_RAN == true").await);
        assert!(t.screen().contains("[ ] one"), "{}", t.screen());
    })
    .await
}

#[tokio::test]
async fn multi_select_toggle_keeps_long_list_scroll_position() {
    local(async {
        let mut t = Term::new(json!([]), 100, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"local items = {}
               for i = 1, 30 do items[i] = ('Item %02d'):format(i) end
               mare.task.spawn(function() mare.ui.select({ title = 'Long list', multi = true, selected = 20, items = items }) end)"#,
        )
        .await;
        t.until("long list", |s| s.contains("Long list") && s.contains("Item 20")).await;
        let visible = |screen: &str| {
            screen.lines().filter(|line| line.contains("Item ")).map(|line| line.replace("[x]", "[ ]")).collect::<Vec<_>>()
        };
        let before = visible(&t.screen());
        t.key(KeyCode::Char(' '), Modifiers::NONE);
        t.step().await;
        let after = t.screen();
        assert!(after.contains("[x] Item 20"), "{after}");
        assert_eq!(visible(&after), before, "toggle must keep the visible list and scroll position");
    })
    .await
}

#[tokio::test]
async fn multi_select_toggle_takes_precedence_over_extra_space_action() {
    local(async {
        let mut t = Term::new(json!([]), 100, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            mare.task.spawn(function()
              mare.ui.select({ title = 'Multi action', multi = true, items = { 'one' },
                keys = { { key = ' ', label = 'other action' } } })
            end)
        "#,
        )
        .await;
        t.until("multi action", |s| s.contains("Multi action") && s.contains("[ ] one")).await;
        t.key(KeyCode::Char(' '), Modifiers::NONE);
        t.step().await;
        assert!(t.screen().contains("Multi action") && t.screen().contains("[x] one"), "{}", t.screen());
    })
    .await
}

#[tokio::test]
async fn multi_select_help_lists_and_runs_space_toggle() {
    local(async {
        let mut t = Term::new(json!([]), 100, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function() mare.ui.select({ title = 'Choices', multi = true, items = { 'one' } }) end)"#,
        )
        .await;
        t.until("choices", |s| s.contains("Choices") && s.contains("[ ] one")).await;
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("key help", |s| s.contains("─ Keys ─")).await;
        t.vt.type_str("toggle");
        t.step().await;
        let screen = t.screen();
        assert!(screen.contains("Space") && screen.contains("toggle selection"), "{screen}");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("checked after help action", |s| s.contains("Choices") && s.contains("[x] one")).await;
    })
    .await
}

#[tokio::test]
async fn multi_select_hints_and_actions_follow_rebinding() {
    local(async {
        let mut t = Term::new(json!([]), 120, 24).await;
        expose(&t.vt.host);
        let registered: (bool, bool) = eval(
            &t.vt.host,
            r#"
            local names = {}
            for _, action in ipairs(mare.keymap.actions()) do names[action.name] = true end
            return names['select.toggle'] == true, names['select.toggle_preview'] == true
        "#,
        )
        .await;
        assert_eq!(registered, (true, true), "modal actions must be discoverable in the keymap API");
        exec(
            &t.vt.host,
            r#"
            mare.keymap.set('select', '<Space>', false)
            mare.keymap.set('select', '<C-x>', 'select.toggle')
            mare.keymap.set('select', '<C-o>', false)
            mare.keymap.set('select', '<C-k>', 'select.toggle_preview')
            mare.task.spawn(function()
              mare.ui.select({ title = 'Rebound choices', multi = true,
                items = { { label = 'one', preview = mare.ui.Line('PREVIEW CONTENT') } } })
            end)
        "#,
        )
        .await;
        t.until("rebound select", |s| s.contains("Rebound choices") && s.contains("PREVIEW CONTENT")).await;
        let screen = t.screen();
        assert!(screen.contains("Ctrl+X") && screen.contains("toggle") && screen.contains("Ctrl+K"), "{screen}");
        assert!(!screen.contains("Space toggle") && !screen.contains("Ctrl+O"), "{screen}");
        t.ctrl('x');
        t.until("rebound toggle", |s| s.contains("[x] one")).await;
        t.ctrl('k');
        t.until("rebound preview", |s| !s.contains("PREVIEW CONTENT")).await;
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("select help", |s| s.contains("─ Keys ─")).await;
        t.vt.type_str("toggle selection");
        t.until("rebound help", |s| s.contains("Ctrl+X") && s.contains("toggle selection")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("select restored", |s| s.contains("Rebound choices") && s.contains("[x] one")).await;
        exec(&t.vt.host, "mare.keymap.set('select', '<C-x>', false); mare.keymap.set('select', '<C-k>', false)").await;
        t.step().await;
        let screen = t.screen();
        assert!(
            !screen.contains("Ctrl+X toggle") && !screen.contains("Space toggle") && !screen.contains("Ctrl+K"),
            "{screen}"
        );
    })
    .await
}

#[tokio::test]
async fn plugin_panel_help_returns_to_the_selected_action() {
    local(async {
        let mut t = Term::new(json!([]), 120, 24).await;
        t.submit("/plugins").await;
        t.until("plugin panel", |s| s.contains("Discover") && s.contains("Installed")).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.until("installed actions", |s| s.contains("Check updates") && s.contains("Clean")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Down, Modifiers::NONE);
        t.step().await;
        let before = t.screen();
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("panel key help", |s| s.contains("─ Keys ─")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("panel restored", |s| s.contains("Installed") && !s.contains("─ Keys ─")).await;
        assert_eq!(t.screen(), before, "help must restore the same tab, selection, and viewport");
    })
    .await
}

/// Preview and explicit confirmation protect clean, ignored, and dirty checkouts alike.
#[tokio::test]
async fn plugin_panel_clean_requires_confirmation_and_previews_candidates() {
    local(async {
        let env = TestEnv::new().await;
        let packages = env.home.path().join("data/packages/github.com/example");
        for name in ["unused", "ignored", "dirty"] {
            let dir = packages.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(".gitignore"), "ignored-file\n").unwrap();
            for args in [
                vec!["init", "-q", "-b", "main"],
                vec!["add", ".gitignore"],
                vec![
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    "fixture",
                ],
                vec!["update-ref", "refs/remotes/origin/main", "HEAD"],
            ] {
                let output = fixture_git(&dir).args(args).output().unwrap();
                assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            }
        }
        std::fs::write(packages.join("ignored/ignored-file"), "keep ignored").unwrap();
        std::fs::write(packages.join("dirty/local-file"), "keep dirty").unwrap();
        std::fs::create_dir_all(env.config_dir()).unwrap();
        let lock = env.config_dir().join("mare-lock.json");
        let lock_bytes =
            br#"{"version":1,"packages":{"stale-entry":{"url":"https://example.invalid/stale","commit":"0123456789abcdef0123456789abcdef01234567"}}}"#;
        std::fs::write(&lock, lock_bytes).unwrap();
        let mut t = Term::in_env(env, json!([]), json!({}), json!({}), 150, 30).await;
        t.submit("/plugins").await;
        t.until("plugin panel", |s| s.contains("Discover") && s.contains("Installed")).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.until("installed actions", |s| s.contains("Clean") && s.contains("Check updates")).await;
        for _ in 0..4 {
            t.key(KeyCode::Down, Modifiers::NONE);
        }
        t.key(KeyCode::Enter, Modifiers::NONE);
        let preview = tokio::time::timeout(
            Duration::from_secs(5),
            t.until("clean preview", |s| {
                s.contains("Clean unused") && s.contains("unused") && s.contains("stale-entry")
            }),
        )
        .await;
        assert!(preview.is_ok(), "clean must show candidates before deleting anything: {}", t.screen());
        assert!(packages.join("unused").exists());
        assert_eq!(std::fs::read(&lock).unwrap(), lock_bytes);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("clean cancelled", |s| s.contains("Installed") && !s.contains("Clean unused")).await;
        assert!(packages.join("unused").exists());
        assert_eq!(std::fs::read(&lock).unwrap(), lock_bytes);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("clean preview again", |s| s.contains("Clean unused")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("clean escaped", |s| s.contains("Installed") && !s.contains("Clean unused")).await;
        assert!(packages.join("unused").exists());
        assert_eq!(std::fs::read(&lock).unwrap(), lock_bytes);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("clean preview for explicit confirmation", |s| s.contains("Clean unused")).await;
        t.key(KeyCode::Left, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("clean finished", |s| s.contains("plugins clean — done")).await;
        assert!(!packages.join("unused").exists());
        assert!(packages.join("ignored/ignored-file").exists());
        assert!(packages.join("dirty/local-file").exists());
        assert!(!std::fs::read_to_string(&lock).unwrap().contains("stale-entry"));
    })
    .await
}

#[tokio::test]
async fn confirm_select_respects_custom_and_empty_accept_labels() {
    local(async {
        let mut t = Term::new(json!([]), 120, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 mare.ui.select({ title = 'Install changes?', kind = 'confirm', accept_label = 'install', items = { 'Yes', 'No' } })
                 mare.ui.select({ title = 'Continue?', kind = 'confirm', accept_label = '', items = { 'Yes', 'No' } })
               end)"#,
        )
        .await;
        t.until("install confirmation", |s| s.contains("Install changes?")).await;
        let screen = t.screen();
        assert!(screen.contains("Enter install") && !screen.contains("Enter confirm"), "{screen}");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("hidden accept confirmation", |s| s.contains("Continue?")).await;
        let bar = t.screen().lines().last().unwrap_or("").to_owned();
        assert!(!bar.contains("Enter confirm") && !bar.contains("Enter select"), "{bar}");
        t.key(KeyCode::Escape, Modifiers::NONE);
    })
    .await
}

/// Issue #1014: when a confirm modal preselects "No" (`selected = 2`), the footer must not claim
/// `Enter <accept_label>` (e.g. `Enter stop`) while "No" is highlighted.
#[tokio::test]
async fn confirm_select_with_no_preselected_shows_accept_label_only_on_yes() {
    local(async {
        let mut t = Term::new(json!([]), 120, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 PICK = mare.ui.select({
                   title = 'Cancel task? Stop running task "job"',
                   kind = 'confirm',
                   accept_label = 'stop',
                   items = {
                     { label = 'Yes', detail = 'request cooperative stop' },
                     { label = 'No', detail = 'return without stopping' },
                   },
                   selected = 2,
                 })
               end)"#,
        )
        .await;
        t.until("task stop confirmation", |s| s.contains("Cancel task?")).await;
        let screen_no = t.screen();
        assert!(
            !screen_no.contains("Enter stop") && screen_no.contains("Enter confirm"),
            "footer must not show 'Enter stop' while No is preselected:\n{screen_no}"
        );
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.until("Yes selected shows Enter stop", |s| s.contains("Enter stop")).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.until("No selected restores Enter confirm", |s| !s.contains("Enter stop") && s.contains("Enter confirm"))
            .await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("dialog closed", |s| !s.contains("Cancel task?")).await;
        let pick: i64 = eval(&t.vt.host, "return PICK").await;
        assert_eq!(pick, 2, "pressing Enter on preselected No must return 2 (No)");
    })
    .await
}

/// The search hint must describe the first Escape action, not also advertise cancellation.
#[tokio::test]
async fn searching_select_shows_only_clear_search_escape_hint() {
    local(async {
        let mut t = Term::new(json!([]), 160, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 R = { mare.ui.select({ title = "SearchHints", items = { "alpha", "beta" }, filter = "a" }) }
               end)"#,
        )
        .await;
        t.until("search hint", |s| s.contains("SearchHints") && s.contains("clear search")).await;
        let screen = t.screen();
        assert!(!screen.contains("Esc cancel"), "{screen}");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("search cleared", |s| s.contains("SearchHints") && s.contains("Esc cancel")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("select cancelled", |s| !s.contains("SearchHints")).await;
    })
    .await
}

/// Select modal keys route through `select` bindings and its hint bar follows rebinds/unbinds.
#[tokio::test]
async fn select_keys_follow_rebinds() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.keymap.set("select", "<C-j>", "select.down")
               mare.task.spawn(function()
                 R1 = { mare.ui.select({ title = "PickOne", items = { "one", "two", "three" } }) }
               end)"#,
        )
        .await;
        t.until("select open", |s| s.contains("PickOne")).await;
        t.key(KeyCode::Char('j'), Modifiers::CONTROL);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("select closed", |s| !s.contains("PickOne")).await;
        assert_eq!(eval::<Option<i64>>(&t.vt.host, "return R1 and R1[1]").await, Some(2));

        exec(
            &t.vt.host,
            r#"mare.keymap.set("select", "<Down>", false)
               mare.task.spawn(function()
                 R2 = { mare.ui.select({ title = "PickTwo", items = { "one", "two", "three" } }) }
               end)"#,
        )
        .await;
        t.until("second select with updated move hint", |s| s.contains("PickTwo") && s.contains("↑/Ctrl+J move")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("second select closed", |s| !s.contains("PickTwo")).await;
        assert_eq!(eval::<Option<i64>>(&t.vt.host, "return R2 and R2[1]").await, Some(1));
    })
    .await
}

/// Printable keys while typing a search append to the filter instead of running `select` bindings.
#[tokio::test]
async fn printable_keys_search_before_select_bindings() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.keymap.set("select", "x", function() _G.X = true end, { desc = "x test" })
               mare.task.spawn(function()
                 R = { mare.ui.select({ title = "FilterOrBind", items = { "alpha", "xray", "zebra" } }) }
               end)"#,
        )
        .await;
        t.until("select open", |s| s.contains("FilterOrBind") && s.contains("zebra")).await;
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.key(KeyCode::Char('x'), Modifiers::NONE);
        t.until("search filtered by x", |s| s.contains("xray") && !s.contains("zebra")).await;
        assert_eq!(eval::<Option<bool>>(&t.vt.host, "return _G.X").await, None);
        // Clear search (`select.back`), then `x` runs the `select` binding.
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("search cleared", |s| s.contains("zebra")).await;
        t.key(KeyCode::Char('x'), Modifiers::NONE);
        t.step().await;
        assert_eq!(eval::<Option<bool>>(&t.vt.host, "return _G.X").await, Some(true));
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("select closed", |s| !s.contains("FilterOrBind")).await;
    })
    .await
}

/// `select.vim` subcontext activates only when `vim = true` and not searching, and obeys unbinds.
#[tokio::test]
async fn vim_select_context() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 R1 = { mare.ui.select({ title = "VimPick", items = { "alpha", "bravo", "charlie", "delta" }, vim = true }) }
               end)"#,
        )
        .await;
        t.until("vim select open", |s| s.contains("VimPick")).await;
        t.key(KeyCode::Char('2'), Modifiers::NONE);
        t.key(KeyCode::Char('j'), Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("vim select closed", |s| !s.contains("VimPick")).await;
        assert_eq!(eval::<Option<i64>>(&t.vt.host, "return R1 and R1[1]").await, Some(3));

        exec(
            &t.vt.host,
            r#"mare.keymap.set("select.vim", "j", false)
               mare.task.spawn(function()
                 R2 = { mare.ui.select({ title = "VimSearch", items = { "alpha", "juliet" }, vim = true }) }
               end)"#,
        )
        .await;
        t.until("second vim select open", |s| s.contains("VimSearch") && s.contains("alpha")).await;
        t.key(KeyCode::Char('j'), Modifiers::NONE);
        t.until("j filtered to juliet", |s| s.contains("juliet") && !s.contains("alpha")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("second vim select closed", |s| !s.contains("VimSearch")).await;
        assert_eq!(eval::<Option<i64>>(&t.vt.host, "return R2 and R2[1]").await, Some(2));
    })
    .await
}

/// `confirm` and `info` modal keys are keymap actions in their contexts.
#[tokio::test]
async fn confirm_and_info_keys_are_actions() {
    local(async {
        let mut t = Term::new(json!([]), 80, 14).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.keymap.set("confirm", "o", "confirm.yes")
               mare.keymap.set("info", "<C-n>", "info.down")"#,
        )
        .await;
        let h = t.vt.host.clone();
        let ans =
            tokio::task::spawn_local(async move { eval::<bool>(&h, "return mare.ui.confirm('ConfirmRebind?')").await });
        t.until("confirm open", |s| s.contains("ConfirmRebind?")).await;
        t.key(KeyCode::Char('o'), Modifiers::NONE);
        t.until("confirm closed", |s| !s.contains("ConfirmRebind?")).await;
        assert!(ans.await.unwrap(), "o bound to confirm.yes should accept");

        exec(
            &t.vt.host,
            r#"local lines = {}
               for i = 1, 30 do lines[i] = string.format("info_row_%02d", i) end
               mare.ui.overlay("InfoScroll", table.concat(lines, "\n"))"#,
        )
        .await;
        t.until("info overlay open", |s| s.contains("InfoScroll") && s.contains("info_row_01")).await;
        t.key(KeyCode::Char('n'), Modifiers::CONTROL);
        t.until("info scrolled down without closing", |s| {
            s.contains("InfoScroll") && !s.contains("info_row_01") && s.contains("info_row_02")
        })
        .await;
        t.key(KeyCode::Char('q'), Modifiers::NONE);
        t.until("unbound key closes info overlay", |s| !s.contains("InfoScroll")).await;
    })
    .await
}

/// Plugin actions named `select.*` bound in `select` execute instead of being swallowed by
/// `modal_action` returning `Some(false)` on unknown ops.
#[tokio::test]
async fn plugin_select_action_runs_inside_select_modal() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"PLUGIN_ACTION_RAN = false
               mare.keymap.action("select.plugin_custom", function()
                 PLUGIN_ACTION_RAN = true
                 mare.ui.notify("plugin select action ok", "info")
               end, { desc = "plugin custom", contexts = { "select" } })
               mare.keymap.set("select", "<C-x>", "select.plugin_custom")
               mare.task.spawn(function()
                 mare.ui.select({ title = "PluginSelectAction", items = { "alpha", "beta" } })
               end)"#,
        )
        .await;
        t.until("select open", |s| s.contains("PluginSelectAction")).await;
        t.key(KeyCode::Char('x'), Modifiers::CONTROL);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("select closed and plugin select action notice shown", |s| {
            !s.contains("PluginSelectAction") && s.contains("plugin select action ok")
        })
        .await;
        assert!(eval::<bool>(&t.vt.host, "return PLUGIN_ACTION_RAN == true").await);
    })
    .await
}

/// Disabling `keymap-default` diagnoses unbound accept/cancel actions in `/hotkeys` and still
/// allows `Ctrl+C` to dismiss modals.
#[tokio::test]
async fn disabled_keymap_default_reports_unbound_accept_cancel_and_ctrl_c_still_closes() {
    local(async {
        let mut t = Term::with(json!([]), json!({"plugins": {"keymap-default": {"enabled": false}}}), 120, 45).await;
        expose(&t.vt.host);
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(&t.vt.host, r#"C.cordis:get("commands"):run("/hotkeys")"#).await;
        t.until("hotkeys reports unbound accept/cancel", |s| {
            s.contains("Key bindings")
                && s.contains("select.accept")
                && s.contains("select.back")
                && s.contains("confirm.accept")
                && s.contains("confirm.cancel")
                && s.contains("help.accept")
                && s.contains("help.cancel")
        })
        .await;
        t.key(KeyCode::Char('q'), Modifiers::NONE);
        t.until("hotkeys closed", |s| !s.contains("Key bindings")).await;

        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 R_DISMISSED = { mare.ui.select({ title = "NoDefaultModal", items = { "one", "two" } }) }
               end)"#,
        )
        .await;
        t.until("select open", |s| s.contains("NoDefaultModal")).await;
        t.key(KeyCode::Char('c'), Modifiers::CONTROL);
        t.until("Ctrl+C closes modal even with keymap-default disabled", |s| !s.contains("NoDefaultModal")).await;
        assert_eq!(
            eval::<Option<String>>(&t.vt.host, "return R_DISMISSED and R_DISMISSED[2]").await.as_deref(),
            Some("interrupted")
        );
    })
    .await
}

/// Faux TUI screen test: a connected MCP server that exposes 0 tools shows `connected`,
/// `0 tools`, and a visible hint in `/mcp` (both in the server picker and in the server detail
/// panel), never silently showing `0 tools` alone.
#[tokio::test]
async fn mcp_panel_shows_hint_for_connected_server_with_zero_tools() {
    local(async {
        let log_dir = tempfile::tempdir().unwrap();
        let log = log_dir.path().join("zero.log");
        let server_cfg = json!({
            "plugins": {
                "mcp": {
                    "servers": {
                        "empty_srv": {
                            "command": fake_mcp_bin(),
                            "args": [
                                "scripted",
                                json!({ "log": log, "capabilities": {}, "tools": [] }).to_string()
                            ],
                            "tier": "direct"
                        }
                    }
                }
            }
        });
        let mut t = Term::with(json!([]), server_cfg, 120, 30).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        global(&t.vt.host, "M", t.vt.host.service_table("mcp").unwrap());
        let deadline = Instant::now() + WAIT;
        loop {
            t.step().await;
            if eval::<bool>(
                &t.vt.host,
                r#"local s = M:list_servers().data[1]
                   return s ~= nil and s.state == "connected""#,
            )
            .await
            {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for empty_srv connected");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        t.submit("/mcp").await;
        t.until("MCP servers picker", |s| s.contains("MCP servers") && s.contains("empty_srv")).await;
        let picker_screen = t.screen();
        assert!(
            picker_screen.contains("empty_srv")
                && picker_screen.contains("connected")
                && picker_screen.contains("0 tools")
                && picker_screen.contains("no tools exposed"),
            "expected connected + 0 tools + hint on /mcp picker screen:\n{picker_screen}"
        );

        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("MCP server details", |s| s.contains("MCP empty_srv")).await;
        let detail_screen = t.screen();
        assert!(
            detail_screen.contains("connected")
                && detail_screen.contains("0 tools")
                && detail_screen.contains("no tools exposed"),
            "expected connected + 0 tools + hint on /mcp detail screen:\n{detail_screen}"
        );
    })
    .await
}

#[tokio::test]
async fn ctrl_p_and_ctrl_n_navigate_pickers_and_help_preserving_preview() {
    local(async {
        let mut t = Term::new(json!([]), 120, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        expose(&t.vt.host);

        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 mare._pick_res = { mare.ui.select({
                   title = "NavSelect",
                   items = {
                     { label = "ItemOne", preview = mare.ui.Line("PV_ONE") },
                     { label = "ItemTwo", preview = mare.ui.Line("PV_TWO") },
                     { label = "ItemThree", preview = mare.ui.Line("PV_THREE") },
                   },
                 }) }
               end)"#,
        )
        .await;
        t.until("select open", |s| s.contains("NavSelect") && s.contains("PV_ONE")).await;
        assert!(t.screen().contains("Ctrl+O toggle preview"), "matching preview hint expected:\n{}", t.screen());
        t.ctrl('n');
        t.until("Ctrl+N moves down to ItemTwo", |s| s.contains("2 of 3") && s.contains("PV_TWO")).await;
        t.ctrl('p');
        t.until("Ctrl+P moves up to ItemOne", |s| s.contains("1 of 3") && s.contains("PV_ONE")).await;
        t.ctrl('o');
        t.until("Ctrl+O hides preview", |s| !s.contains("PV_ONE")).await;
        t.ctrl('o');
        t.until("Ctrl+O restores preview", |s| s.contains("PV_ONE")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("select closed", |s| !s.contains("NavSelect")).await;

        // Shortcut help also supports Ctrl+N / Ctrl+P.
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("help open", |s| s.contains("─ Keys ─") && s.contains(" 1 of ")).await;
        t.ctrl('n');
        t.until("Ctrl+N moves down in help", |s| s.contains(" 2 of ")).await;
        t.ctrl('p');
        t.until("Ctrl+P moves up in help", |s| s.contains(" 1 of ")).await;
    })
    .await
}

#[tokio::test]
async fn ctrl_t_opens_transcript_while_approval_pending_and_returns_to_same_approval() {
    local(async {
        let history_lines: String =
            (0..24).map(|i| format!("EARLIER_TRANSCRIPT_ROW_{i:02}")).collect::<Vec<_>>().join("\n");
        let script = json!([
            { "text": history_lines },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "A" } }] },
            { "text": "wrote a" },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "b.txt", "content": "B" } }] },
            { "text": "denied b" }
        ]);
        let cfg =
            json!({ "reduce_motion": true, "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut t = Term::with(script, cfg, 130, 26).await;
        let cwd = t._env.cwd.clone();

        t.submit("seed history").await;
        t.idle().await;

        t.submit("write a").await;
        t.until("approval dialog open", |s| s.contains("Allow write?") && s.contains("1 of 5")).await;
        assert!(
            t.screen().contains("Ctrl+T transcript"),
            "wide approval hints should advertise Ctrl+T:\n{}",
            t.screen()
        );

        // Move selection to choice 2 ("Allow this exact call for this session (a)") before opening transcript.
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("selection moved to 2 of 5", |s| s.contains("2 of 5")).await;

        t.ctrl('t');
        t.step().await;
        assert!(t.vt.transcript_open(), "Ctrl+T must open transcript while approval is pending");
        t.until_vt("transcript opened over pending approval", |t| t.vt.transcript_open()).await;
        let ts_screen = t.screen();
        assert!(ts_screen.contains("Transcript (expanded)"), "transcript header missing:\n{ts_screen}");
        assert!(
            !ts_screen.contains("Allow write?"),
            "approval modal must hide while inspecting transcript:\n{ts_screen}"
        );

        // Scroll to top and search inside transcript while approval remains pending.
        t.key(KeyCode::Char('g'), Modifiers::NONE);
        t.until("scrolled to top", |s| s.contains("EARLIER_TRANSCRIPT_ROW_00")).await;
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.vt.type_str("EARLIER_TRANSCRIPT_ROW_05");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("search match shown", |s| s.contains("/EARLIER_TRANSCRIPT_ROW_05") && s.contains(" of ")).await;
        // First Esc clears search; second Esc closes transcript and restores the exact approval state.
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
        assert!(t.vt.transcript_open(), "first Esc clears transcript search first");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("returned from transcript to approval", |t| !t.vt.transcript_open() && t.vt.has_modal()).await;
        let restored = t.screen();
        assert!(
            restored.contains("Allow write?") && restored.contains("2 of 5"),
            "pending approval selection 2 of 5 must be preserved:\n{restored}"
        );
        assert!(!cwd.join("a.txt").exists(), "inspecting transcript must not auto-answer approval");

        // Confirm the preserved selection (2: allow_session) with Enter.
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert_eq!(std::fs::read_to_string(cwd.join("a.txt")).ok().as_deref(), Some("A"));

        // Second approval: inspect with Ctrl+T, close with `q`, then deny with `n` + reason.
        t.submit("write b").await;
        t.until("second approval open", |s| s.contains("Allow write?") && s.contains("b.txt")).await;
        t.ctrl('t');
        t.until_vt("transcript opened on second approval", |t| t.vt.transcript_open()).await;
        t.key(KeyCode::Char('q'), Modifiers::NONE);
        t.until_vt("q returns to second approval", |t| !t.vt.transcript_open() && t.vt.has_modal()).await;
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("reason input opens after deny", |s| s.contains("Tell the model why")).await;
        t.vt.type_str("keep b out");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert!(!cwd.join("b.txt").exists(), "denied b.txt must not be written");
    })
    .await
}

#[tokio::test]
async fn suspended_approval_blocks_incoming_delayed_approvals_and_respects_cancel() {
    local(async {
        let mut t = Term::new(json!([]), 100, 24).await;
        t.vt.wait_startup_settled().await;
        expose(&t.vt.host);

        exec(
            &t.vt.host,
            r#"
            TOK1 = mare.task.token()
            TOK2 = mare.task.token()
            RES1, RES2 = "pending", "pending"
            local b1 = { owner = "test", turn = "t1", request = "r1", snapshot = "s1" }
            local b2 = { owner = "test", turn = "t1", request = "r2", snapshot = "s2" }
            APPROVAL_LEASE1 = mare.approvals.register_snapshot(b1, { call = { name = "write", arguments = { path = "1.txt" }, protected_arguments = false }, info = {} })
            APPROVAL_LEASE2 = mare.approvals.register_snapshot(b2, { call = { name = "write", arguments = { path = "2.txt" }, protected_arguments = false }, info = {} })
            mare.task.spawn(function()
                local _lease <close> = APPROVAL_LEASE1
                APPROVAL_LEASE1 = nil
                RES1 = mare.ui.approve({ approval_binding = b1, approval_arguments = { path = "1.txt" }, tool = "write", choices = { "allow", "deny" }, cancel = TOK1 }) or "nil"
            end)
            "#,
        )
        .await;
        t.until("first approval visible", |s| s.contains("1.txt") && s.contains("Allow once")).await;

        // Inspect transcript while first approval is pending.
        t.ctrl('t');
        t.until_vt("transcript open", |t| t.vt.transcript_open() && !t.vt.has_modal()).await;

        // Second approval arrives while transcript is open for the suspended first approval:
        // it must queue behind the suspended approval instead of covering the transcript.
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                local _lease <close> = APPROVAL_LEASE2
                APPROVAL_LEASE2 = nil
                RES2 = mare.ui.approve({ approval_binding = { owner = "test", turn = "t1", request = "r2", snapshot = "s2" }, approval_arguments = { path = "2.txt" }, tool = "write", choices = { "allow", "deny" }, cancel = TOK2 }) or "nil"
            end)"#,
        )
        .await;
        wait_delayed_modal(&mut t, 1).await;
        t.step().await;
        assert!(t.vt.transcript_open(), "transcript must remain open");
        assert!(!t.vt.has_modal(), "queued second approval must not jump ahead of suspended approval");
        assert_eq!(t.vt.delayed_modal_count(), 1, "second approval must wait in delayed_approvals");

        // Cancel first approval while transcript is open; second approval promotes instead of cancelled first.
        exec(&t.vt.host, "TOK1:cancel()").await;
        t.until_vt("second approval promoted after first cancelled", |t| t.vt.transcript_open() && t.vt.has_modal()).await;
        assert!(t.screen().contains("2.txt"), "cancelled first approval must not return; second approval expected:\n{}", t.screen());
        assert_eq!(eval::<String>(&t.vt.host, "return RES1").await, "nil");

        // Second approval can also suspend to finish inspecting transcript, then return on close.
        t.ctrl('t');
        t.until_vt("transcript uncovered again", |t| t.vt.transcript_open() && !t.vt.has_modal()).await;
        t.ctrl('t');
        t.until_vt("transcript closed, second approval restored", |t| !t.vt.transcript_open() && t.vt.has_modal()).await;
        assert!(t.screen().contains("2.txt"), "second approval must return on close:\n{}", t.screen());

        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.until_vt("second approval answered", |t| !t.vt.has_modal()).await;
        assert_eq!(eval::<String>(&t.vt.host, "return RES2").await, "allow");
    })
    .await
}

#[tokio::test]
async fn approval_help_menu_lists_ctrl_t_and_custom_select_approval_rebinding_works() {
    local(async {
        let mut t = Term::new(json!([]), 110, 24).await;
        t.vt.wait_startup_settled().await;
        expose(&t.vt.host);

        // Non-approval select must NOT expose `select.transcript` in `?` help.
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function() mare.ui.select({ title = "PlainPick", items = { "alpha" } }) end)"#,
        )
        .await;
        t.until("plain select open", |s| s.contains("PlainPick")).await;
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("plain help open", |s| s.contains("─ Keys ─")).await;
        assert!(
            !t.screen().contains("inspect the transcript"),
            "non-approval select help must not list select.transcript:\n{}",
            t.screen()
        );
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("back to plain select", |s| s.contains("PlainPick")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("plain select closed", |s| !s.contains("PlainPick")).await;

        // Approval modal `?` help lists `Ctrl+T inspect the transcript` and invokes it on Enter.
        exec(
            &t.vt.host,
            r#"
            RES_HELP = "pending"
            local b = { owner = "test", turn = "t1", request = "help-r1", snapshot = "help-s1" }
            local lease = mare.approvals.register_snapshot(b, { call = { name = "write", arguments = { path = "h.txt" }, protected_arguments = false }, info = {} })
            mare.task.spawn(function()
                local _lease <close> = lease
                RES_HELP = mare.ui.approve({ approval_binding = b, approval_arguments = { path = "h.txt" }, tool = "write", choices = { "allow", "deny" } }) or "nil"
            end)
            "#,
        )
        .await;
        t.until("approval open", |s| s.contains("Allow write?") && s.contains("h.txt")).await;
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("approval help open", |s| s.contains("─ Keys ─") && s.contains("inspect the transcript")).await;
        assert!(
            !t.screen().contains("toggle preview"),
            "approval help must omit non-approval toggle preview:\n{}",
            t.screen()
        );
        t.vt.type_str("inspect");
        t.until("filtered to inspect the transcript", |s| s.contains("Ctrl+T") && s.contains("inspect the transcript")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("help action opened transcript", |t| t.vt.transcript_open() && !t.vt.has_modal()).await;
        t.key(KeyCode::Char('q'), Modifiers::NONE);
        t.until_vt("transcript closed, approval returned", |t| !t.vt.transcript_open() && t.vt.has_modal()).await;

        // User rebinding on `select.approval` (F4 -> select.transcript) works and <C-t> unbind applies cleanly.
        exec(
            &t.vt.host,
            r#"
            mare.keymap.set("select.approval", "<F4>", "select.transcript")
            mare.keymap.set("select.approval", "<C-t>", false)
            "#,
        )
        .await;
        t.ctrl('t');
        t.step().await;
        assert!(!t.vt.transcript_open(), "unbound Ctrl+T must not open transcript");
        t.key(KeyCode::Function(4), Modifiers::NONE);
        t.until_vt("rebound F4 opens transcript", |t| t.vt.transcript_open()).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("returned to approval", |t| !t.vt.transcript_open() && t.vt.has_modal()).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.until_vt("approval resolved", |t| !t.vt.has_modal()).await;
        assert_eq!(eval::<String>(&t.vt.host, "return RES_HELP").await, "allow");
    })
    .await
}

#[tokio::test]
async fn suspended_approval_cancel_surfaces_deferred_info_overlay_on_transcript_close() {
    local(async {
        let mut t = Term::new(json!([]), 100, 24).await;
        t.vt.wait_startup_settled().await;
        expose(&t.vt.host);

        exec(
            &t.vt.host,
            r#"
            OV_TOK = mare.task.token()
            OV_RES = "pending"
            local b = { owner = "test", turn = "t1", request = "ov-r1", snapshot = "ov-s1" }
            local lease = mare.approvals.register_snapshot(b, { call = { name = "write", arguments = { path = "ov.txt" }, protected_arguments = false }, info = {} })
            mare.task.spawn(function()
                local _lease <close> = lease
                OV_RES = mare.ui.approve({ approval_binding = b, approval_arguments = { path = "ov.txt" }, tool = "write", choices = { "allow", "deny" }, cancel = OV_TOK }) or "nil"
            end)
            "#,
        )
        .await;
        t.until("approval visible", |s| s.contains("Allow write?") && s.contains("ov.txt")).await;

        // Suspend approval into transcript inspection, then push a Modal::Info overlay (defers to modal_stack).
        t.ctrl('t');
        t.until_vt("transcript open", |t| t.vt.transcript_open() && !t.vt.has_modal()).await;
        exec(&t.vt.host, r#"mare.ui.overlay("DeferredInfo", mare.ui.Line("OVERLAY_BODY_286"))"#).await;
        t.step().await;
        assert!(!t.vt.has_modal(), "overlay must defer to modal_stack while approval is suspended");

        // Cancel the suspended approval while transcript is still open, then close transcript.
        exec(&t.vt.host, "OV_TOK:cancel()").await;
        t.step().await;
        t.ctrl('t');
        t.until_vt("transcript closed and deferred info surfaced", |t| !t.vt.transcript_open() && t.vt.has_modal()).await;
        assert!(
            t.screen().contains("DeferredInfo") && t.screen().contains("OVERLAY_BODY_286"),
            "deferred Modal::Info must surface after suspended approval cancel + transcript close:\n{}",
            t.screen()
        );
        assert_eq!(eval::<String>(&t.vt.host, "return OV_RES").await, "nil");
    })
    .await
}

#[tokio::test]
async fn which_key_box_shows_continuations_for_select_approval_and_select_vim() {
    local(async {
        let mut t = Term::new(json!([]), 100, 24).await;
        t.vt.wait_startup_settled().await;
        expose(&t.vt.host);

        exec(
            &t.vt.host,
            r#"
            mare.keymap.set("select.approval", "<C-x> t", "select.transcript", { desc = "inspect via chord" })
            mare.keymap.set("select.vim", "z z", "select.top", { desc = "vim chord top" })
            WK_RES = "pending"
            local b = { owner = "test", turn = "t1", request = "wk-r1", snapshot = "wk-s1" }
            local lease = mare.approvals.register_snapshot(b, { call = { name = "write", arguments = { path = "wk.txt" }, protected_arguments = false }, info = {} })
            mare.task.spawn(function()
                local _lease <close> = lease
                WK_RES = mare.ui.approve({ approval_binding = b, approval_arguments = { path = "wk.txt" }, tool = "write", choices = { "allow", "deny" } }) or "nil"
            end)
            "#,
        )
        .await;
        t.until("approval visible", |s| s.contains("Allow write?") && s.contains("wk.txt")).await;

        t.ctrl('x');
        t.until("select.approval which-key popup shown", |s| s.contains("inspect via chord")).await;
        t.key(KeyCode::Char('t'), Modifiers::NONE);
        t.until_vt("chord opened transcript", |t| t.vt.transcript_open() && !t.vt.has_modal()).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("returned to approval", |t| !t.vt.transcript_open() && t.vt.has_modal()).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.until_vt("approval answered", |t| !t.vt.has_modal()).await;
        assert_eq!(eval::<String>(&t.vt.host, "return WK_RES").await, "allow");

        // Verify `select.vim` sequence continuations also render in which_key_box.
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function() mare.ui.select({ title = "VimChordPick", vim = true, allow_search = false, items = { "one", "two" } }) end)"#,
        )
        .await;
        t.until("vim select visible", |s| s.contains("VimChordPick")).await;
        t.key(KeyCode::Char('z'), Modifiers::NONE);
        t.until("select.vim which-key popup shown", |s| s.contains("vim chord top")).await;
        t.key(KeyCode::Char('z'), Modifiers::NONE);
        t.step().await;
    })
    .await
}

#[tokio::test]
async fn ctrl_t_during_approval_over_plugin_transcript_switches_to_conversation_transcript() {
    local(async {
        let script = json!([{ "text": "CONVERSATION_HISTORY_LINE_286" }]);
        let mut t = Term::new(script, 110, 24).await;
        t.vt.wait_startup_settled().await;
        expose(&t.vt.host);

        t.submit("seed history").await;
        t.idle().await;

        exec(
            &t.vt.host,
            r#"
            mare.ui.transcript("PluginView286", mare.ui.Lines({
                "PLUGIN_VIEW_LINE_286_A",
                "PLUGIN_VIEW_LINE_286_B",
            }))
            "#,
        )
        .await;
        t.until("plugin transcript open", |s| {
            s.contains("PluginView286") && s.contains("PLUGIN_VIEW_LINE_286_A")
        })
        .await;

        // Trigger an approval modal while the plugin view is open underneath.
        exec(
            &t.vt.host,
            r#"
            PV_RES = "pending"
            local b = { owner = "test", turn = "t1", request = "pv-r1", snapshot = "pv-s1" }
            local lease = mare.approvals.register_snapshot(b, { call = { name = "write", arguments = { path = "pv.txt" }, protected_arguments = false }, info = {} })
            mare.task.spawn(function()
                local _lease <close> = lease
                PV_RES = mare.ui.approve({ approval_binding = b, approval_arguments = { path = "pv.txt" }, tool = "write", choices = { "allow", "deny" } }) or "nil"
            end)
            "#,
        )
        .await;
        t.until("approval open over plugin view", |s| s.contains("Allow write?") && s.contains("pv.txt")).await;

        // Pressing Ctrl+T must clear the plugin view and open the built-in conversation transcript.
        t.ctrl('t');
        t.until_vt("conversation transcript opened", |t| t.vt.transcript_open() && !t.vt.has_modal()).await;
        let ts_screen = t.screen();
        assert!(
            ts_screen.contains("Transcript (expanded)") && ts_screen.contains("CONVERSATION_HISTORY_LINE_286"),
            "Ctrl+T during approval must show built-in conversation transcript, got:\n{ts_screen}"
        );
        assert!(
            !ts_screen.contains("PluginView286") && !ts_screen.contains("PLUGIN_VIEW_LINE_286_A"),
            "plugin view must be cleared rather than uncovered on Ctrl+T:\n{ts_screen}"
        );

        // Esc closes transcript and restores the pending approval modal.
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("returned to approval", |t| !t.vt.transcript_open() && t.vt.has_modal()).await;
        assert!(t.screen().contains("Allow write?") && t.screen().contains("pv.txt"));

        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.until_vt("approval answered", |t| !t.vt.has_modal()).await;
        assert_eq!(eval::<String>(&t.vt.host, "return PV_RES").await, "allow");
    })
    .await
}

#[tokio::test]
async fn approval_dialog_sanitizes_external_labels_in_rendered_tui() {
    local(async {
        let mut t = Term::new(json!([]), 110, 28).await;
        t.vt.wait_startup_settled().await;
        expose(&t.vt.host);

        exec(
            &t.vt.host,
            r#"
            APPROVAL_RES = "pending"
            local b = { owner = "sub", turn = "t1", request = "san-r1", snapshot = "san-s1" }
            local raw_args = { command = "echo \x1b[31mraw-arg\x1b[0m", path = "/tmp/a\u{200d}b" }
            local lease = mare.approvals.register_snapshot(b, {
                call = {
                    name = "exec\x1b[31m\u{202e}",
                    arguments = raw_args,
                    protected_arguments = false,
                    origin = { kind = "subagent", label = "worker\x1b[2J\u{202a}A\u{200c}B" },
                },
                info = {
                    approval_detail = {
                        server = "srv\x1b[33m\u{200d}1",
                        command = "echo \x1b[31mraw-arg\x1b[0m",
                    },
                },
                verdict = {
                    reason = "ignored when reason_details present",
                    reason_details = {
                        "warn\u{202e}\x1b[31m\u{e007f}",
                        "Run \x1b]8;;https://evil.example\x07safe\x1b]8;;\x07\u{200b}cmd\u{e0041}",
                    },
                },
            })
            mare.task.spawn(function()
                local _lease <close> = lease
                APPROVAL_RES = mare.ui.approve({
                    approval_binding = b,
                    approval_arguments = raw_args,
                    tool = "exec\x1b[31m\u{202e}",
                    choices = { "allow", "deny" },
                }) or "nil"
            end)
            "#,
        )
        .await;

        t.until("sanitized approval modal visible", |s| s.contains("Allow exec") && s.contains("workerA\u{200c}B"))
            .await;
        let screen = t.screen();
        assert!(screen.contains("workerA\u{200c}B"), "ZWNJ joiner should be preserved cleanly: {screen}");
        assert!(screen.contains("warn"), "sanitized reason detail should remain visible: {screen}");
        assert!(screen.contains("safecmd"), "control/invisible spoofing must be stripped: {screen}");
        for bad in ['\x1b', '\u{202e}', '\u{202a}', '\u{200b}', '\u{e0041}', '\u{e007f}'] {
            assert!(!screen.contains(bad), "modal screen must not contain {bad:?}: {screen}");
        }
        // Raw ANSI inside frozen approval arguments must remain unaltered in the snapshot/preview.
        assert!(screen.contains("raw-arg"), "frozen command argument context must remain visible: {screen}");

        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.until_vt("approval answered", |t| !t.vt.has_modal()).await;
        assert_eq!(eval::<String>(&t.vt.host, "return APPROVAL_RES").await, "allow");
    })
    .await
}

/// Issue #795: tool calls denied at approval (with or without a reason) must leave a denied row in
/// the live transcript and rebuild as denied on replay, never as a red past-tense `"Wrote ..."` row.
#[tokio::test]
async fn denied_tool_call_renders_denied_row_live_and_rebuilds_cleanly_after_retry() {
    local(async {
        let script = json!([
            {
                "tool_calls": [{ "name": "write", "arguments": { "path": "notes/ro.txt", "content": "one" } }],
                "text": ""
            },
            { "text": "understood first denial" },
            {
                "tool_calls": [{ "name": "write", "arguments": { "path": "notes/ro2.txt", "content": "two" } }],
                "text": ""
            },
            { "text": "understood second denial" }
        ]);
        let cfg =
            json!({ "reduce_motion": true, "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut t = Term::with(script, cfg, 110, 26).await;
        expose(&t.vt.host);
        let cwd = t._env.cwd.clone();

        // 1. Deny without reason (`n` -> Enter on empty reason modal, or skip reason via Esc/Enter).
        t.submit("write first file").await;
        t.until("first approval dialog open", |s| s.contains("Allow write?") && s.contains("notes/ro.txt")).await;
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("deny reason prompt opens", |s| s.contains("Tell the model why")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("first reply settled", |s| s.contains("understood first denial")).await;
        t.idle().await;

        assert!(!cwd.join("notes/ro.txt").exists(), "denied first write must not touch disk");
        let live1 = t.history();
        assert!(
            live1.contains("Write notes/ro.txt") && live1.contains("— denied"),
            "live transcript missing denied row without reason:\n{live1}"
        );
        assert!(!live1.contains("Wrote notes/ro.txt"), "live transcript must never say Wrote:\n{live1}");

        // 2. Deny with explicit reason.
        t.submit("write second file").await;
        t.until("second approval dialog open", |s| s.contains("Allow write?") && s.contains("notes/ro2.txt")).await;
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("second deny reason prompt opens", |s| s.contains("Tell the model why")).await;
        t.vt.type_str("protected folder");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("second reply settled", |s| s.contains("understood second denial")).await;
        t.idle().await;

        assert!(!cwd.join("notes/ro2.txt").exists(), "denied second write must not touch disk");
        let live2 = t.history();
        assert!(
            live2.contains("Write notes/ro2.txt") && live2.contains("— denied: protected folder"),
            "live transcript missing denied row with reason:\n{live2}"
        );
        assert!(!live2.contains("Wrote notes/ro2.txt"), "live transcript must never say Wrote:\n{live2}");

        // 3. Rebuild transcript from persisted session messages (as `/retry` / `/tree` / resume does).
        let msgs_json: String = eval(&t.vt.host, "return mare.json.encode(C.cordis:get('agent'):messages())").await;
        let msgs: Value = serde_json::from_str(&msgs_json).unwrap();
        t.vt.host.emit_json("session/loaded", json!({ "messages": msgs })).await;
        t.until("rebuilt transcript settled", |s| s.contains("understood second denial")).await;
        let rebuilt = t.history();
        assert!(
            rebuilt.contains("Write notes/ro.txt") && rebuilt.contains("— denied"),
            "rebuilt transcript missing first denied row:\n{rebuilt}"
        );
        assert!(
            rebuilt.contains("Write notes/ro2.txt") && rebuilt.contains("— denied: protected folder"),
            "rebuilt transcript missing second denied row:\n{rebuilt}"
        );
        assert!(
            !rebuilt.contains("Wrote notes/ro"),
            "rebuilt transcript must never emit red Wrote success verb for denied calls:\n{rebuilt}"
        );
    })
    .await
}

/// Issue #238: confirmation dialogs and non-search selection modals expose the native terminal
/// cursor on the focused button (`[Y]es` / `[N]o`) and highlighted item row respectively.
#[tokio::test]
async fn native_cursor_tracks_focus_in_confirm_and_non_search_select_modals() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup settled", |t| t.vt.startup_finished()).await;
        expose(&t.vt.host);

        // 1. Confirm modal: cursor sits on [Y]es initially and moves right onto [N]o on <Right>.
        exec(&t.vt.host, r#"mare.task.spawn(function() mare.ui.confirm("Proceed with action?") end)"#).await;
        t.until("confirm open", |s| s.contains("Proceed with action?")).await;
        assert!(!t.parser.screen().hide_cursor(), "confirm modal must show native terminal cursor");
        let (cr_yes, cc_yes) = t.parser.screen().cursor_position();
        let yes_line = t.screen().lines().nth(cr_yes as usize).unwrap_or("").to_string();
        assert!(yes_line.contains("[Y]es") && yes_line.contains("[N]o"), "confirm row {cr_yes}: {yes_line:?}");
        t.key(KeyCode::Right, Modifiers::NONE);
        t.step().await;
        assert!(!t.parser.screen().hide_cursor());
        let (cr_no, cc_no) = t.parser.screen().cursor_position();
        assert_eq!(cr_no, cr_yes, "toggling confirm choice keeps same row");
        assert!(cc_no > cc_yes, "toggling to No must move cursor right: yes={cc_yes} no={cc_no}");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("confirm closed", |s| !s.contains("Proceed with action?")).await;

        // 2. Non-search select modal: cursor sits on highlighted item row and tracks <Down>/<Up>.
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 mare.ui.select({ title = "PickOne", allow_search = false, items = { "alpha", "beta", "gamma" } })
               end)"#,
        )
        .await;
        t.until("non-search select open", |s| s.contains("PickOne") && s.contains("alpha")).await;
        assert!(!t.parser.screen().hide_cursor(), "non-search select must show native cursor");
        let (sr0, _sc0) = t.parser.screen().cursor_position();
        let row0_text = t.screen().lines().nth(sr0 as usize).unwrap_or("").to_string();
        assert!(row0_text.contains("alpha"), "row {sr0} should contain alpha: {row0_text:?}");

        t.key(KeyCode::Down, Modifiers::NONE);
        t.step().await;
        let (sr1, _sc1) = t.parser.screen().cursor_position();
        let row1_text = t.screen().lines().nth(sr1 as usize).unwrap_or("").to_string();
        assert!(sr1 > sr0, "Down must move native cursor down: sr0={sr0} sr1={sr1}");
        assert!(row1_text.contains("beta"), "row {sr1} should contain beta: {row1_text:?}");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("select closed", |s| !s.contains("PickOne")).await;
    })
    .await
}

/// Issue #871: `/mcp` detail dialog on a tight 40x10 terminal surfaces `state:` and `tier:` first,
/// includes a scroll hint key, and reveals remaining metadata (`transport:`, `source:`) when scrolled.
#[tokio::test]
async fn mcp_detail_dialog_shows_key_fields_first_and_scroll_hint_on_short_screen() {
    local(async {
        let mut t = Term::build(json!([]), json!({}), json!({}), 40, 10, |env| {
            std::fs::write(
                env.cwd.join(".mcp.json"),
                json!({
                    "mcpServers": {
                        "broken-871": {
                            "command": "/bin/false",
                            "tier": "deferred"
                        }
                    }
                })
                .to_string(),
            )
            .unwrap();
        })
        .await;
        t.until("mcp start approval prompt", |s| s.contains("Start the MCP server")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("mcp start approval dismissed", |s| !s.contains("Start the MCP server")).await;
        t.until_vt("startup settled", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        t.submit("/mcp").await;
        t.until("mcp picker shows broken-871", |s| s.contains("broken-871")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("mcp detail dialog opens with key metadata", |s| s.contains("state:") && s.contains("tier:")).await;
        let initial = t.screen();
        assert!(initial.contains("more (Ctrl+"), "expected scroll hint with key on 40x10 mcp detail:\n{initial}");

        // The state text above is longer while the approval is still being recorded, so scroll line by line.
        let key_fields = |s: &str| s.contains("transport:") || s.contains("source:");
        for _ in 0..40 {
            if key_fields(&t.screen()) {
                break;
            }
            t.key(KeyCode::Down, Modifiers::CONTROL);
            t.step().await;
        }
        t.until("mcp detail scrolled to transport and source", key_fields).await;
    })
    .await
}

/// Regression for #103: invalid-argument tool calls render the real `"Invalid arguments: ..."`
/// error in compact transcript output instead of `"— denied"`.
#[tokio::test]
async fn invalid_tool_arguments_render_real_error_instead_of_denied_in_compact_transcript() {
    local(async {
        let script = json!([
            {
                "tool_calls": [{ "name": "write", "arguments": { "path": 123 } }],
                "text": ""
            },
            { "text": "fixed arguments next" }
        ]);
        let mut t = Term::with(script, json!({ "reduce_motion": true }), 110, 26).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        t.submit("bad write").await;
        t.until("reply settled", |s| s.contains("fixed arguments next")).await;
        t.idle().await;

        let live = t.history();
        assert!(
            live.contains("Invalid arguments:"),
            "compact transcript must display the real invalid-arguments error:\n{live}"
        );
        assert!(!live.contains("— denied"), "invalid arguments must not render as denied:\n{live}");
    })
    .await
}

/// Regression for #990/#103: non-string `bash.command` (e.g. an array) must render safely via
/// `bash_node` in compact transcript without crashing on `cmd .. "\n"` or dropping the card.
#[tokio::test]
async fn invalid_non_string_bash_command_renders_without_crashing() {
    local(async {
        let script = json!([
            {
                "tool_calls": [{ "name": "bash", "arguments": { "command": ["echo", "hi"] } }],
                "text": ""
            },
            { "text": "used string command next" }
        ]);
        let mut t = Term::with(script, json!({ "reduce_motion": true }), 110, 26).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        t.submit("bad bash").await;
        t.until("reply settled", |s| s.contains("used string command next")).await;
        t.idle().await;

        let live = t.history();
        assert!(
            live.contains(r#"Ran ["echo","hi"]"#) && live.contains("Invalid arguments:"),
            "compact transcript must render non-string bash command and its invalid-arguments error:\n{live}"
        );
        assert!(!live.contains("— denied"), "invalid bash arguments must not render as denied:\n{live}");
    })
    .await
}

/// Regression for #990/#103: `session/loaded` replay (`/resume`) must safely classify and render
/// non-string tool arguments (e.g. `bash.command` array, `read.path` integer) without aborting
/// `session/loaded` or dropping subsequent turns.
#[tokio::test]
async fn invalid_non_string_bash_command_replays_cleanly_on_session_loaded_and_resume() {
    local(async {
        let script = json!([
            {
                "tool_calls": [{ "name": "bash", "arguments": { "command": ["echo", "hi"] } }],
                "text": ""
            },
            { "text": "used string command next" },
            {
                "tool_calls": [{ "name": "read", "arguments": { "path": 42 } }],
                "text": ""
            },
            { "text": "post invalid bash turn" }
        ]);
        let mut t = Term::with(script, json!({ "reduce_motion": true }), 110, 26).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        t.submit("bad bash").await;
        t.until("first turn settled", |s| s.contains("used string command next")).await;
        t.idle().await;

        t.submit("bad read").await;
        t.until("second turn settled", |s| s.contains("post invalid bash turn")).await;
        t.idle().await;

        global(&t.vt.host, "S", t.vt.host.service_table("session").unwrap());
        let sid: String = eval(&t.vt.host, "return S:info().session_id").await;
        t.submit(&format!("/resume {sid}")).await;
        t.until("resumed transcript replays subsequent turn", |s| {
            s.contains("Resumed") && s.contains("post invalid bash turn")
        })
        .await;

        let replayed = t.history();
        assert!(
            replayed.contains(r#"Ran ["echo","hi"]"#)
                && replayed.contains("Invalid arguments:")
                && replayed.contains("post invalid bash turn"),
            "resumed transcript must replay invalid non-string calls and later turns cleanly:\n{replayed}"
        );
        assert!(
            !replayed.contains("— denied") && !replayed.contains("session/loaded"),
            "resumed transcript must not show denied or session/loaded hook error:\n{replayed}"
        );
    })
    .await
}

/// Issue #870 & #872: Startup MCP approval dialog ignores keystrokes (no search filter trap) and
/// `/mcp` surfaces `config_errors` directly in the dialog body when `.mcp.json` has invalid entries.
#[tokio::test]
async fn startup_mcp_approval_ignores_typing_and_slash_mcp_shows_config_errors() {
    local(async {
        let mut t = Term::build(json!([]), json!({}), json!({}), 80, 24, |env| {
            std::fs::write(
                env.cwd.join(".mcp.json"),
                json!({
                    "mcpServers": {
                        "valid-870": { "command": "/bin/false", "tier": "deferred" },
                        "bad name 872": { "command": "/bin/false" }
                    }
                })
                .to_string(),
            )
            .unwrap();
        })
        .await;

        t.until("mcp start approval prompt", |s| s.contains("Start the MCP server")).await;
        t.vt.type_str("zzz");
        t.step().await;
        let after_typing = t.screen();
        assert!(
            after_typing.contains("Start the MCP server") && !after_typing.contains("zzz"),
            "startup MCP approval must not capture typing into a search filter:\n{after_typing}"
        );

        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("mcp start approval dismissed", |s| !s.contains("Start the MCP server")).await;
        t.until_vt("startup settled", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();

        t.submit("/mcp").await;
        t.until("mcp picker shows config error and valid server", |s| {
            s.contains("valid-870") && s.contains("bad name 872")
        })
        .await;
    })
    .await
}
