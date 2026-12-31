//! TUI `$` skill completion (`context/skill_completion.lua`) and command-argument isolation
//! (`app/input/completion.rs`).

use super::*;

fn write_skill(dir: &std::path::Path, subdir: &str, frontmatter: &str) {
    let path = dir.join(subdir).join("SKILL.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("---\n{frontmatter}\n---\nSkill body for {subdir}.\n")).unwrap();
}

fn context_cfg(env: &TestEnv, disabled: &[&str]) -> Value {
    let dir = env.home.path().join("tui-skills").display().to_string();
    json!({
        "plugins": {
            "context": {
                "skill_dirs": [dir],
                "disabled_skills": disabled,
            },
            "permissions": { "enabled": true, "preset": "auto" },
        }
    })
}

async fn start_with_skills(
    script: Value,
    w: u16,
    h: u16,
    disabled: &[&str],
    extra: Value,
    prepare: impl FnOnce(&std::path::Path),
) -> Term {
    let env = TestEnv::new().await;
    let dir = env.home.path().join("tui-skills");
    std::fs::create_dir_all(&dir).unwrap();
    prepare(&dir);
    let mut cfg = context_cfg(&env, disabled);
    if let (Some(base), Some(ext)) = (cfg.as_object_mut(), extra.as_object()) {
        for (k, v) in ext {
            base.insert(k.clone(), v.clone());
        }
    }
    let mut t = Term::in_env(env, script, cfg, json!({}), w, h).await;
    t.until_vt("startup", |t| !t.vt.starting()).await;
    t.vt.dismiss_notices();
    t
}

#[tokio::test]
async fn dollar_completion_offers_only_mentionable_enabled_skills_and_reuses_space() {
    local(async {
        let mut t = start_with_skills(json!([]), 100, 24, &["muted-skill"], json!({}), |dir| {
            write_skill(dir, "release-notes", "name: release-notes\ndescription: Draft release notes");
            write_skill(
                dir,
                "hidden-model",
                "name: hidden-model\ndescription: User-only skill\ndisable-model-invocation: true",
            );
            write_skill(dir, "muted-skill", "name: muted-skill\ndescription: Disabled skill");
            write_skill(dir, "bad-dot", "name: bad.dot\ndescription: Dot in name");
            write_skill(dir, "bad-colon", "name: bad:colon\ndescription: Colon in name");
            write_skill(dir, "bad-space", "name: bad space\ndescription: Space in name");
            write_skill(dir, "alpha_1", "name: alpha_1\ndescription: Valid underscore");
            write_skill(dir, "BETA", "name: BETA\ndescription: Valid uppercase");
        })
        .await;

        t.vt.type_str("$");
        t.until("skill popup lists mentionable skills", |s| {
            s.contains("$release-notes") && s.contains("$hidden-model") && s.contains("$alpha_1") && s.contains("$BETA")
        })
        .await;
        let screen = t.screen();
        assert!(!screen.contains("muted-skill"), "disabled skill must not be offered:\n{screen}");
        assert!(!screen.contains("bad.dot"), "dotted name must not be offered:\n{screen}");
        assert!(!screen.contains("bad:colon"), "colon name must not be offered:\n{screen}");
        assert!(!screen.contains("bad space"), "spaced name must not be offered:\n{screen}");

        // Fuzzy match narrows to release-notes.
        t.vt.type_str("rn");
        t.until("fuzzy match narrows to release-notes", |s| {
            s.contains("Completions")
                && s.contains("$release-notes")
                && !s.contains("$hidden-model")
                && !s.contains("$alpha_1")
        })
        .await;

        // Accepting before an existing space reuses that space instead of doubling it.
        t.vt.type_str(" before");
        for _ in 0.." before".len() {
            t.key(KeyCode::Left, Modifiers::NONE);
        }
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.until("reopened popup for $rn", |s| s.contains("Completions") && s.contains("$release-notes")).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "$release-notes before");
    })
    .await
}

#[tokio::test]
async fn dollar_completion_tracks_added_removed_skills_and_reload() {
    local(async {
        let mut t = start_with_skills(json!([]), 100, 24, &[], json!({}), |dir| {
            write_skill(dir, "alpha", "name: alpha\ndescription: Alpha skill");
        })
        .await;
        let dir = t.owned._env.home.path().join("tui-skills");

        t.vt.type_str("$");
        t.until("initial alpha", |s| s.contains("$alpha")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("popup closed", |s| !s.contains("$alpha")).await;

        write_skill(&dir, "gamma", "name: gamma\ndescription: Gamma skill");
        std::fs::remove_dir_all(dir.join("alpha")).unwrap();

        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.vt.type_str("$");
        t.until("gamma appears and alpha vanishes", |s| {
            s.contains("Completions") && s.contains("$gamma") && !s.contains("$alpha")
        })
        .await;

        // Reloading the context plugin retracts and re-registers the source cleanly.
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Backspace, Modifiers::NONE);
        expose(&t.vt.host);
        exec(&t.vt.host, r#"mare.reload()"#).await;
        t.step().await;
        t.vt.type_str("$");
        t.until("gamma still offered after reload", |s| s.contains("Completions") && s.contains("$gamma")).await;
    })
    .await
}

#[tokio::test]
async fn dollar_completion_never_gets_in_the_way() {
    local(async {
        let mut t = start_with_skills(json!(vec![json!({ "text": "ok" }); 8]), 100, 24, &[], json!({}), |dir| {
            write_skill(dir, "alpha", "name: alpha\ndescription: Alpha skill");
            write_skill(dir, "beta", "name: beta\ndescription: Beta skill");
        })
        .await;
        expose(&t.vt.host);

        // Register a slash command with its own argument completion.
        exec(
            &t.vt.host,
            r#"
            C.cordis:get("commands"):register("demo", {
                description = "demo command",
                complete = function()
                    return { { label = "opt-one", insert = "opt-one" } }
                end,
                run = function() end,
            })
            "#,
        )
        .await;

        let last_user_text = r#"
            local msgs = A:list_messages().data
            for i = #msgs, 1, -1 do
                if msgs[i].role == "user" then
                    local t = msgs[i].content[1] and msgs[i].content[1].text or ""
                    if not t:match("^<system%-reminder>") then return t end
                end
            end
            return ""
        "#;

        // `$HOME`, `$5`, `$(cmd)` open no popup and Enter sends them as typed.
        for phrase in ["$HOME", "$5", "$(cmd)"] {
            let before = t.vt.turns_ended();
            t.vt.type_str(phrase);
            t.step().await;
            assert_eq!(t.vt.completion_popup_state(), (false, false), "no popup for {phrase}");
            t.key(KeyCode::Enter, Modifiers::NONE);
            t.until_vt(&format!("sent {phrase}"), |t| t.vt.turns_ended() == before + 1).await;
            let sent: String = eval(&t.vt.host, last_user_text).await;
            assert_eq!(sent, phrase, "prompt must be sent as typed");
        }

        // Middle of a word (`a$alpha`) never opens completion, even on Tab.
        t.vt.type_str("a$alpha");
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.completion_popup_state(), (false, false), "no popup mid-word");
        for _ in 0.."a$alpha".len() {
            t.key(KeyCode::Backspace, Modifiers::NONE);
        }

        // Shell mode (`!echo $`) never opens skill completion, even on Tab.
        t.vt.type_str("!echo $");
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.completion_popup_state(), (false, false), "no popup in shell mode");
        for _ in 0.."!echo $".len() {
            t.key(KeyCode::Backspace, Modifiers::NONE);
        }

        // `cost is $` + Esc closes the list, does not reopen, and Enter sends as typed.
        let before = t.vt.turns_ended();
        t.vt.type_str("cost is $");
        t.until("popup opens for bare $", |s| s.contains("Completions") && s.contains("$alpha")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("popup closes on Esc", |s| !s.contains("Completions")).await;
        t.step().await;
        assert_eq!(t.vt.completion_popup_state(), (false, false), "Esc must keep popup closed");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("sent cost is $", |t| t.vt.turns_ended() == before + 1).await;
        let sent: String = eval(&t.vt.host, last_user_text).await;
        assert_eq!(sent, "cost is $");

        // Inside a `/command` whose own argument completion is open, skills are not mixed in.
        t.vt.type_str("/demo $");
        t.until("demo command argument completion opens", |s| s.contains("opt-one")).await;
        assert!(!t.screen().contains("$alpha"), "skills must not pollute /demo completion:\n{}", t.screen());
        t.key(KeyCode::Escape, Modifiers::NONE);
        for _ in 0.."/demo $".len() {
            t.key(KeyCode::Backspace, Modifiers::NONE);
        }

        // After `/skill:alpha `, `$be` still offers `$beta`.
        t.vt.type_str("/skill:alpha $be");
        t.until("skill completion works after /skill:alpha", |s| s.contains("$beta")).await;
    })
    .await
}

#[tokio::test]
async fn dollar_completion_with_no_skills_opens_no_empty_popup() {
    local(async {
        let mut t = start_with_skills(json!([]), 80, 24, &["plugin-authoring"], json!({}), |_dir| {}).await;
        expose(&t.vt.host);
        let items: usize = eval(&t.vt.host, r#"return #mare.ui.completion.collect({ token = "$" })"#).await;
        assert_eq!(items, 0, "expected no completion items with all skills absent/disabled");
        t.vt.type_str("$");
        t.step().await;
        assert_eq!(t.vt.completion_popup_state(), (false, false), "no empty popup when there are no skills");
    })
    .await
}

#[tokio::test]
async fn dollar_completion_sanitizes_handles_200_skills_narrow_and_a11y() {
    local(async {
        let extra = json!({
            "icons": "ascii",
            "terminal_caps": [{ "caps": { "screen_reader": true } }],
        });
        let mut t = start_with_skills(json!([]), 40, 20, &[], extra, |dir| {
            for i in 0..199 {
                let name = format!("skill-{i:03}");
                let long_desc = "日本語の説明文です".repeat(8);
                write_skill(dir, &name, &format!("name: {name}\ndescription: {long_desc}"));
            }
            // Literal YAML double-quoted escapes (CSI, OSC, BEL, BS, RTL override, newline).
            let path = dir.join("tricky").join("SKILL.md");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let raw = "---\nname: tricky\ndescription: \"line1\\nline2\\t\\e[31mRED\\e[0m\\e]52;c;AAAA\\a\\b\\u202Eend\"\n---\nBody.\n";
            std::fs::write(path, raw).unwrap();
        })
        .await;

        t.vt.type_str("$");
        t.until("popup opens for 200 skills", |s| s.contains("Completions") && s.contains("$skill-000")).await;
        let screen = t.screen();
        assert!(!screen.contains('\x1b'), "no raw escape in screen");
        for line in screen.lines() {
            assert!(
                mare_shared::style::str_width(line) <= 40,
                "row overflows 40 cols (w={}): {line:?}",
                mare_shared::style::str_width(line)
            );
        }

        // Fuzzy match finds skill-198 at the end of 200 skills.
        t.vt.type_str("skill-198");
        t.until("fuzzy finds skill-198", |s| s.contains("Completions") && s.contains("$skill-198")).await;
        for _ in 0.."skill-198".len() {
            t.key(KeyCode::Backspace, Modifiers::NONE);
        }

        // Control characters, ANSI escapes, OSC, bidi overrides and newlines never reach the terminal.
        t.vt.type_str("tricky");
        t.until("tricky skill appears", |s| s.contains("Completions") && s.contains("$tricky")).await;
        let s = t.screen();
        assert!(s.contains("line1 line2"), "expected collapsed one-line detail:\n{s}");
        assert!(!s.contains("52;c;AAAA"), "OSC payload leaked:\n{s}");
        assert!(!s.contains('\x07') && !s.contains('\x08') && !s.contains('\u{202E}'), "control char leaked:\n{s}");
        for line in s.lines() {
            assert!(
                mare_shared::style::str_width(line) <= 40,
                "row overflows 40 cols (w={}): {line:?}",
                mare_shared::style::str_width(line)
            );
        }
    })
    .await
}

/// Reproduces the Windows/slow-disk timeout defect: when the initial skill directory read takes
/// longer than `DEFAULT_TIMEOUT_MS` (1000 ms), `complete` times out, yet the plugin-owned read
/// task must finish instead of being cancelled so the next key gets the list without restarting.
#[tokio::test]
async fn dollar_completion_read_exceeding_timeout_is_not_lost() {
    local(async {
        let mut t = start_with_skills(json!([]), 100, 24, &[], json!({}), |dir| {
            write_skill(dir, "alpha", "name: alpha\ndescription: Alpha skill");
        })
        .await;
        let dir = t.owned._env.home.path().join("tui-skills").display().to_string();
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            &format!(
                r#"
                TARGET_DIR = {dir:?}
                CALLS = 0
                STARTED = false
                CALL1_DONE = false
                local tx, rx = mare.task.channel(1)
                RELEASE_TX = tx
                ORIG_LIST = mare.fs.list
                mare.fs.list = function(p, opts)
                    if type(p) == "string" and p == TARGET_DIR then
                        CALLS = CALLS + 1
                        local n = CALLS
                        if n == 1 then
                            STARTED = true
                            rx:recv()
                            local a, b, c = ORIG_LIST(p, opts)
                            CALL1_DONE = true
                            return a, b, c
                        end
                    end
                    return ORIG_LIST(p, opts)
                end
                "#,
            ),
        )
        .await;

        t.vt.type_str("$");
        t.until_vt("first read started", |t| {
            eval::<bool>(&t.vt.host, "return STARTED == true").now_or_never().unwrap_or(false)
        })
        .await;
        // Wait past DEFAULT_TIMEOUT_MS (1000 ms) so `complete` times out while Call 1 is blocked.
        tokio::time::sleep(Duration::from_millis(1250)).await;
        t.step().await;
        assert_eq!(t.vt.completion_popup_state(), (false, false), "no popup before slow read finishes");

        // Release the blocked first read: it must still finish and fill the cache.
        exec(&t.vt.host, r#"RELEASE_TX:try_send(true)"#).await;
        t.until_vt("first read finishes after timeout", |t| {
            eval::<bool>(&t.vt.host, "return CALL1_DONE == true").now_or_never().unwrap_or(false)
        })
        .await;

        // Next key reuses the completed first read without starting a second scan.
        t.vt.type_str("a");
        t.until("popup opens from completed cache", |s| s.contains("Completions") && s.contains("$alpha")).await;
        let calls: usize = eval(&t.vt.host, "return CALLS").await;
        assert_eq!(calls, 1, "first read must finish and be reused without restarting");
    })
    .await
}

/// While a refresh is slow, a warm cache serves the last known list immediately and runs at most
/// one refresh task behind; once that task completes, the next `$` shows the updated list.
#[tokio::test]
async fn dollar_completion_warm_cache_serves_stale_during_slow_refresh() {
    local(async {
        let mut t = start_with_skills(json!([]), 100, 24, &[], json!({}), |dir| {
            write_skill(dir, "alpha", "name: alpha\ndescription: Alpha skill");
        })
        .await;
        let dir = t.owned._env.home.path().join("tui-skills");
        let dir_str = dir.display().to_string();

        t.vt.type_str("$");
        t.until("warm cache loads alpha", |s| s.contains("Completions") && s.contains("$alpha")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("popup closed", |s| !s.contains("Completions")).await;

        write_skill(&dir, "gamma", "name: gamma\ndescription: Gamma skill");
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            &format!(
                r#"
                TARGET_DIR = {dir_str:?}
                REFRESH_CALLS = 0
                REFRESH_STARTED = false
                REFRESH_DONE = false
                local tx, rx = mare.task.channel(1)
                REFRESH_TX = tx
                ORIG_LIST = mare.fs.list
                mare.fs.list = function(p, opts)
                    if type(p) == "string" and p == TARGET_DIR then
                        REFRESH_CALLS = REFRESH_CALLS + 1
                        if REFRESH_CALLS == 1 then
                            REFRESH_STARTED = true
                            rx:recv()
                            local a, b, c = ORIG_LIST(p, opts)
                            REFRESH_DONE = true
                            return a, b, c
                        end
                    end
                    return ORIG_LIST(p, opts)
                end
                "#,
            ),
        )
        .await;

        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.vt.type_str("$");
        t.until_vt("refresh started", |t| {
            eval::<bool>(&t.vt.host, "return REFRESH_STARTED == true").now_or_never().unwrap_or(false)
        })
        .await;
        // Must serve stale `$alpha` well before the 1000 ms timeout while refresh stays blocked.
        t.until("serves stale alpha during slow refresh", |s| s.contains("Completions") && s.contains("$alpha")).await;

        // Re-triggering `$` while refresh is still in flight must NOT spawn a second read.
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.vt.type_str("$");
        t.until("serves stale alpha again", |s| s.contains("Completions") && s.contains("$alpha")).await;
        let calls: usize = eval(&t.vt.host, "return REFRESH_CALLS").await;
        assert_eq!(calls, 1, "at most one refresh task may run at a time");

        exec(&t.vt.host, r#"REFRESH_TX:try_send(true)"#).await;
        t.until_vt("refresh completes", |t| {
            eval::<bool>(&t.vt.host, "return REFRESH_DONE == true").now_or_never().unwrap_or(false)
        })
        .await;

        // `REFRESH_DONE` fires when `mare.fs.list` returns, before `enabled_skills()` finishes
        // reading `SKILL.md` files and replacing the cache; re-trigger `$` until `$gamma` lands.
        let deadline = Instant::now() + WAIT;
        loop {
            t.key(KeyCode::Escape, Modifiers::NONE);
            t.until("popup closed before re-triggering $", |s| !s.contains("Completions")).await;
            t.key(KeyCode::Backspace, Modifiers::NONE);
            t.vt.type_str("$");
            t.until("completion popup after refresh", |s| s.contains("Completions")).await;
            if t.screen().contains("$gamma") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "next $ did not show updated gamma after refresh; screen:\n{}",
                t.screen()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
}

/// A failed read is never cached, and workspace/session changes or reload during an in-flight
/// read discard the stale result so it can never repopulate the cache.
#[tokio::test]
async fn dollar_completion_failed_read_not_cached_and_invalidation_drops_inflight() {
    local(async {
        let mut t = start_with_skills(json!([]), 100, 24, &[], json!({}), |dir| {
            write_skill(dir, "alpha", "name: alpha\ndescription: Alpha skill");
        })
        .await;
        let dir = t.owned._env.home.path().join("tui-skills");
        let dir_str = dir.display().to_string();
        expose(&t.vt.host);

        // 1) Initial read error must not be cached as empty.
        exec(
            &t.vt.host,
            &format!(
                r#"
                TARGET_DIR = {dir_str:?}
                ORIG_LIST = mare.fs.list
                FAIL_NEXT = true
                mare.fs.list = function(p, opts)
                    if FAIL_NEXT and type(p) == "string" and p == TARGET_DIR then
                        error("simulated disk failure")
                    end
                    return ORIG_LIST(p, opts)
                end
                "#,
            ),
        )
        .await;
        t.vt.type_str("$");
        t.step().await;
        assert_eq!(t.vt.completion_popup_state(), (false, false), "failed read opens no popup");

        exec(&t.vt.host, "FAIL_NEXT = false").await;
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.vt.type_str("$");
        t.until("retry after failed read loads alpha", |s| s.contains("Completions") && s.contains("$alpha")).await;

        // 2) `workspace/changed` and `session/changed` during an in-flight read drop the old list.
        for event in ["workspace/changed", "session/changed"] {
            t.key(KeyCode::Escape, Modifiers::NONE);
            t.key(KeyCode::Backspace, Modifiers::NONE);
            let new_name = if event == "workspace/changed" { "after-ws" } else { "after-sess" };
            exec(
                &t.vt.host,
                r#"
                BLOCK_STARTED = false
                BLOCK_RELEASED = false
                local tx, rx = mare.task.channel(1)
                BLOCK_TX = tx
                BLOCK_ARMED = true
                mare.fs.list = function(p, opts)
                    if BLOCK_ARMED and type(p) == "string" and p == TARGET_DIR then
                        BLOCK_ARMED = false
                        BLOCK_STARTED = true
                        rx:recv()
                        BLOCK_RELEASED = true
                        return { { name = "stale-ghost", kind = "dir" } }
                    end
                    return ORIG_LIST(p, opts)
                end
                "#,
            )
            .await;

            t.vt.type_str("$");
            t.until_vt(&format!("blocked read started before {event}"), |t| {
                eval::<bool>(&t.vt.host, "return BLOCK_STARTED == true").now_or_never().unwrap_or(false)
            })
            .await;

            write_skill(&dir, new_name, &format!("name: {new_name}\ndescription: Fresh after {event}"));
            exec(&t.vt.host, &format!(r#"C.cordis.bus:emit({event:?}, {{}})"#)).await;
            exec(&t.vt.host, r#"BLOCK_TX:try_send(true)"#).await;
            t.step().await;

            t.key(KeyCode::Escape, Modifiers::NONE);
            t.key(KeyCode::Backspace, Modifiers::NONE);
            t.vt.type_str("$");
            t.until(&format!("fresh skill after {event}"), |s| {
                s.contains("Completions") && s.contains(&format!("${new_name}"))
            })
            .await;
            assert!(!t.screen().contains("stale-ghost"), "stale read leaked past {event}:\n{}", t.screen());
        }

        // 3) Reload during an in-flight read leaves the reloaded plugin clean.
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Backspace, Modifiers::NONE);
        exec(
            &t.vt.host,
            r#"
            RELOAD_STARTED = false
            local tx, rx = mare.task.channel(1)
            RELOAD_TX = tx
            RELOAD_ARMED = true
            mare.fs.list = function(p, opts)
                if RELOAD_ARMED and type(p) == "string" and p == TARGET_DIR then
                    RELOAD_ARMED = false
                    RELOAD_STARTED = true
                    rx:recv()
                    return { { name = "stale-reload", kind = "dir" } }
                end
                return ORIG_LIST(p, opts)
            end
            "#,
        )
        .await;
        t.vt.type_str("$");
        t.until_vt("blocked read started before reload", |t| {
            eval::<bool>(&t.vt.host, "return RELOAD_STARTED == true").now_or_never().unwrap_or(false)
        })
        .await;
        exec(&t.vt.host, r#"mare.reload()"#).await;
        exec(&t.vt.host, r#"RELOAD_TX:try_send(true)"#).await;
        t.step().await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.vt.type_str("$");
        t.until("fresh skill after reload", |s| s.contains("Completions") && s.contains("$after-sess")).await;
        assert!(!t.screen().contains("stale-reload"), "stale read leaked past reload:\n{}", t.screen());
    })
    .await
}
