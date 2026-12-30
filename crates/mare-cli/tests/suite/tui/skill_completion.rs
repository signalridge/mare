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
