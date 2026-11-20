//! The `context` plugin's inputs (SPEC §5.5, §3.3): skills per the Agent Skills spec with a real
//! YAML parser and lenient validation (pi skills.ts:310-330), prompt templates sharing that
//! parser, AGENTS.md budget / BOM / blank / duplicate / read-error handling (Codex
//! agents_md_tests.rs, dsh agent-instructions), and `@file` references (file-ref).

use crate::common::*;
use serde_json::{Value, json};

fn write(path: &std::path::Path, text: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn fixtures(dir: &str) -> String {
    format!("{}/tests/fixtures/{dir}", env!("CARGO_MANIFEST_DIR"))
}

async fn context_host(env: &TestEnv, cfg: Value) -> std::sync::Arc<mare_host::Host> {
    let h = env.host().faux(json!([{ "text": "ok" }])).config(cfg).no_session().build().await;
    expose(&h);
    global(&h, "X", h.service_table("context").unwrap());
    global(&h, "CMD", h.service_table("commands").unwrap());
    h
}

fn to_json(h: &mare_host::Host, v: mlua::Value) -> Value {
    mare_shared::lua::lua_to_json(h.lua(), v).unwrap()
}

/// Synthetic samples (tests/fixtures/skills): `>` and `|` blocks, escaped quotes, a metadata map,
/// comments, unknown keys, a missing name, an invalid name, an empty description, invalid YAML
/// and a same-named skill in a later directory.
#[tokio::test]
async fn skills_follow_the_agent_skills_spec_leniently() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "context": { "skill_dirs": [fixtures("skills"), fixtures("skills-extra")] } } });
        let h = context_host(&env, cfg).await;
        let skills: mlua::Value = eval(&h, "return X:skills()").await;
        let skills = to_json(&h, skills);
        let by_name = |n: &str| skills.as_array().unwrap().iter().find(|s| s["name"] == n).cloned();
        let mut names: Vec<&str> = skills.as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
        names.sort();
        assert_eq!(
            names,
            ["Bad_Name--", "colon-in-value", "folded", "full-spec", "literal", "no-name", "quoted"],
            "only the empty description is skipped; the collision keeps the first"
        );
        assert_eq!(
            by_name("folded").unwrap()["description"],
            "FOLDED-START Review pull requests for correctness and style.\nFOLDED-PARA second paragraph."
        );
        assert!(by_name("folded").unwrap()["path"].as_str().unwrap().contains("/skills/folded/"), "first one wins");
        assert_eq!(by_name("literal").unwrap()["description"], "LITERAL-LINE-1\nLITERAL-LINE-2");
        assert_eq!(
            by_name("quoted").unwrap()["description"],
            "Use when the user says \"ship it\": run the release\tchecklist (café)"
        );
        let full = by_name("full-spec").unwrap();
        assert_eq!(full["license"], "Apache-2.0");
        assert_eq!(full["compatibility"], "Requires git and network access");
        assert_eq!(full["allowed_tools"], "Bash(git:*) Read");
        assert_eq!(full["metadata"], json!({ "author": "example-org", "version": "1.0" }));
        assert_eq!(full["argument_hint"], "[pr-number] [--draft]");
        assert_eq!((&full["frontmatter"]["tier"], &full["frontmatter"]["surface"]), (&json!(2), &json!("cli")));
        assert_eq!(
            by_name("colon-in-value").unwrap()["description"],
            "Use when: the value has an unquoted colon (not valid YAML)"
        );

        let probs: mlua::Value = eval(&h, "return X:skill_problems()").await;
        let probs = to_json(&h, probs);
        let about = |dir: &str| -> Vec<(String, bool)> {
            probs
                .as_array()
                .unwrap()
                .iter()
                .filter(|p| p["path"].as_str().unwrap().ends_with(&format!("/{dir}/SKILL.md")))
                .map(|p| (p["message"].as_str().unwrap().to_string(), p["skipped"] == true))
                .collect()
        };
        assert!(about("full-spec").is_empty() && about("no-name").is_empty() && about("literal").is_empty(), "{probs}");
        let bad = about("Bad_Name");
        assert!(bad.iter().any(|(m, _)| m.contains("invalid characters")) && bad.iter().all(|(_, s)| !s), "{bad:?}");
        assert!(bad.iter().any(|(m, _)| m.contains("start or end with a hyphen")), "{bad:?}");
        assert_eq!(about("empty-description"), [("description is required; skill skipped".to_string(), true)]);
        assert!(about("colon-in-value").iter().any(|(m, s)| m.contains("not valid YAML") && !s));
        let dup: Vec<_> =
            probs.as_array().unwrap().iter().filter(|p| p["message"].as_str().unwrap().contains("collides")).collect();
        assert_eq!(dup.len(), 1, "{probs}");
        assert!(dup[0]["path"].as_str().unwrap().contains("skills-extra"), "the later one is reported: {probs}");

        // the system prompt lists them; the `/` menu shows argument-hint dim after the name
        let prompt: String = eval(&h, "return (X:system_prompt())").await;
        assert!(prompt.contains("FOLDED-PARA") && !prompt.contains("empty-description"), "{prompt}");
        let menu: Value = mare_shared::lua::lua_to_json(
            h.lua(),
            eval(
                &h,
                r#"return mare.ui.completion.collect({ token = "/skill:full", start = 0, line_index = 0, force = true })"#,
            )
            .await,
        )
        .unwrap();
        let item = menu.as_array().and_then(|a| a.first().cloned()).expect("a menu item");
        assert_eq!((&item["label"], &item["hint"]), (&json!("/skill:full-spec"), &json!("[pr-number] [--draft]")));
        // /skill:<name> sends the body without the frontmatter
        exec(&h, r#"CMD:run("/skill:full-spec 42")"#).await;
        wait_until(WAIT_SECS, "the skill prompt", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"return mare.json.encode(A:list_messages().data):find("FULL-SPEC-BODY", 1, true) ~= nil"#,
                )
                .await
            }
        })
        .await;
        let sent: String = eval(&h, "return A:list_messages().data[1].content[1].text").await;
        assert!(!sent.contains("argument-hint") && sent.ends_with("42"), "{sent}");

        // the skill commands follow the commands service: a new one (/reload commands) gets them
        // again, though context (its optional dependent) does not restart
        wait_until(WAIT_SECS, "the skill prompt's turn to end", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return not A:get().busy").await }
        })
        .await;
        h.kernel.reload(Some("commands")).await.unwrap();
        global(&h, "CMD", h.service_table("commands").unwrap());
        // context's follower registers them on the new service (reading the files may yield)
        wait_until(WAIT_SECS, "/skill:<name> after /reload commands", || {
            let h = h.clone();
            async move {
                eval::<bool>(&h, r#"return CMD:get("skill:full-spec") ~= nil and CMD:get("skills") ~= nil"#).await
            }
        })
        .await;

        // `mare doctor` lists the problems and fails because skills were dropped
        let check: mlua::Value = eval(
            &h,
            r#"local checks = {} C.cordis:get("bus"):emit("doctor", checks)
               for _, c in ipairs(checks) do if c.name == "skills" then return c end end"#,
        )
        .await;
        let check = to_json(&h, check);
        assert_eq!(check["ok"], false, "{check}");
        assert!(check["detail"].as_str().unwrap().starts_with("7 loaded, 2 skipped"), "{check}");
        h.shutdown().await;
    })
    .await
}

/// The user's real skills (473 SKILL.md in ~/.agents/skills, ~/.claude/skills, ~/.harnesses/skills
/// and plugin dirs): `MARE_TEST_SKILL_CORPUS=dir[:dir…]` (`;` on Windows). Every SKILL.md below
/// those dirs goes through the context plugin; none may be dropped or read line by line for a YAML
/// error, and
/// block-scalar descriptions must come out as text, not `>` / `|`.
#[tokio::test]
async fn skill_corpus_parses_without_drops() {
    let Ok(roots) = std::env::var("MARE_TEST_SKILL_CORPUS") else {
        return; // opt-in: needs a real corpus
    };
    local(async {
        // every SKILL.md below the roots, following symlinks (each real directory once)
        let (mut files, mut seen) = (vec![], std::collections::HashSet::new());
        let mut stack: Vec<std::path::PathBuf> =
            std::env::split_paths(&roots).filter(|r| !r.as_os_str().is_empty()).collect();
        while let Some(dir) = stack.pop() {
            if !dunce::canonicalize(&dir).is_ok_and(|real| seen.insert(real)) {
                continue;
            }
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if e.file_name() == "SKILL.md" {
                    files.push(p);
                }
            }
        }
        files.sort();
        // the plugin scans <skill_dir>/<name>/SKILL.md: every parent of a skill directory is one
        let mut dirs: Vec<String> =
            files.iter().filter_map(|f| f.parent()?.parent().map(|d| d.display().to_string())).collect();
        dirs.sort();
        dirs.dedup();
        let env = TestEnv::new().await;
        let h = context_host(&env, json!({ "plugins": { "context": { "skill_dirs": dirs } } })).await;
        let skills: mlua::Value = eval(&h, "return X:skills()").await;
        let skills = to_json(&h, skills);
        let probs: mlua::Value = eval(&h, "return X:skill_problems()").await;
        let probs = to_json(&h, probs);
        let probs = probs.as_array().cloned().unwrap_or_default();
        let count = |f: &dyn Fn(&str) -> bool| probs.iter().filter(|p| f(p["message"].as_str().unwrap_or(""))).count();
        let yaml_errors = count(&|m| m.contains("YAML"));
        let no_description = count(&|m| m.contains("description is required"));
        let collisions = count(&|m| m.contains("collides"));
        let name_warnings = count(&|m| m.starts_with("name "));
        let loaded = skills.as_array().unwrap();
        let mut multi = 0;
        for f in &files {
            let raw = std::fs::read_to_string(f).unwrap_or_default();
            // `description: >` / `|` (with an optional chomping indicator) inside the frontmatter
            let block = raw.lines().skip(1).take_while(|l| l.trim_end() != "---").any(|l| {
                let v = l.strip_prefix("description:").map(str::trim);
                matches!(v, Some(">" | "|" | ">-" | "|-" | ">+" | "|+"))
            });
            if block {
                multi += 1;
                let path = f.display().to_string();
                let sk = loaded.iter().find(|s| s["path"] == path.as_str());
                if let Some(sk) = sk {
                    let d = sk["description"].as_str().unwrap();
                    assert!(d.len() > 20 && !d.starts_with('>') && !d.starts_with('|'), "{path}: {d:?}");
                }
            }
        }
        eprintln!(
            "skill corpus: {} SKILL.md in {} dirs; {} loaded; {} YAML errors, {} without description, \
             {} name collisions, {} name warnings, {} block-scalar descriptions",
            files.len(),
            dirs.len(),
            loaded.len(),
            yaml_errors,
            no_description,
            collisions,
            name_warnings,
            multi
        );
        assert_eq!(yaml_errors, 0, "{probs:?}");
        assert_eq!(no_description, 0, "{probs:?}");
        assert_eq!(loaded.len() + collisions, files.len(), "every file loads or loses a name collision");
        h.shutdown().await;
    })
    .await
}

/// Prompt templates share the YAML frontmatter reader: multi-line descriptions, Claude Code's
/// `argument-hint` (dim after the name in the `/` menu), unknown keys ignored silently.
#[tokio::test]
async fn prompt_templates_read_yaml_frontmatter_and_show_the_argument_hint() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.home.path().join("prompts");
        write(
            &dir.join("explain.md"),
            "---\ndescription: >\n  Review a file\n  carefully\nargument-hint: \"<file> [focus]\"\ntier: 1\nsurface: [cli, tui]\n---\nREVIEW $ARGUMENTS now\n",
        );
        let cfg = json!({ "plugins": { "context": { "prompt_dirs": [dir.display().to_string()] } } });
        let h = context_host(&env, cfg).await;
        let (desc, args): (String, String) =
            eval(&h, r#"local c = CMD:get("explain") return c.description, c.args"#).await;
        assert_eq!((desc.as_str(), args.as_str()), ("Review a file carefully", "<file> [focus]"));
        let menu: Value = mare_shared::lua::lua_to_json(
            h.lua(),
            eval(
                &h,
                r#"return mare.ui.completion.collect({ token = "/expl", start = 0, line_index = 0, force = true })"#,
            )
            .await,
        )
        .unwrap();
        let item = menu.as_array().and_then(|a| a.first().cloned()).expect("a menu item");
        assert_eq!(item["hint"], "<file> [focus]");
        exec(&h, r#"CMD:run("/explain src/a.rs")"#).await;
        wait_until(WAIT_SECS, "the template prompt", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #A:list_messages().data > 0").await }
        })
        .await;
        let sent: String = eval(&h, "return A:list_messages().data[1].content[1].text").await;
        assert_eq!(sent.trim(), "REVIEW src/a.rs now");
        h.shutdown().await;
    })
    .await
}

/// Codex agents_md_tests.rs / dsh agent-instructions: the budget keeps the file nearest the cwd
/// and cuts the farthest without splitting a character; BOMs go; blank files are skipped (the
/// next name is used); one file reached twice (symlink or same content) counts once; an
/// unreadable file falls back to the next name; invalid UTF-8 is replaced; a 0 budget is off.
#[tokio::test]
async fn agents_md_budget_keeps_the_nearest_file_and_skips_blank_bom_duplicate_and_unreadable_files() {
    local(async {
        let env = TestEnv::new().await;
        let root = env.cwd.clone();
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::create_dir_all(root.join(".git/refs")).unwrap();
        write(&root.join(".git/HEAD"), "ref: refs/heads/main\n");
        write(&root.join("AGENTS.md"), format!("ROOT-DOC {}", "中".repeat(100)));
        write(&root.join("a/AGENTS.md"), "\u{feff}A-DOC");
        write(&root.join("a/b/AGENTS.md"), "  \n\t\n");
        write(&root.join("a/b/CLAUDE.md"), "B-CLAUDE");
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("a/AGENTS.md"), root.join("a/b/c/AGENTS.md")).unwrap();
        // needs Developer Mode or an elevated token, as on CI runners
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(root.join("a/AGENTS.md"), root.join("a/b/c/AGENTS.md")).unwrap();
        std::fs::create_dir_all(root.join("a/b/c/d/AGENTS.md")).unwrap(); // unreadable: a directory
        write(&root.join("a/b/c/d/CLAUDE.md"), "D-CLAUDE");
        write(&env.config_dir().join("AGENTS.md"), b"USER\xffDOC");
        let cwd = root.join("a/b/c/d");
        // user (10 bytes after U+FFFD) + D + B + A, and 10 bytes of the root file: "ROOT-DOC "
        // plus a third of a 中 — which must not be split
        let budget = 10 + 8 + 8 + 5 + 10;
        let mut b =
            env.host().no_session().config(json!({ "plugins": { "context": { "project_doc_max_bytes": budget } } }));
        b.opts.cwd = cwd.clone();
        b.opts.project_trusted = true;
        let h = b.build().await;
        global(&h, "X", h.service_table("context").unwrap());
        let raw: mlua::LuaString = eval(&h, "return (X:system_prompt())").await;
        let prompt = std::str::from_utf8(&raw.as_bytes()).expect("valid UTF-8 after the cut").to_string();
        let at = |s: &str| prompt.find(s).unwrap_or_else(|| panic!("{s} missing: {prompt}"));
        // reading order: the user file, then root → cwd; the symlinked A-DOC counts once, at the
        // nearer of its two paths (c/AGENTS.md)
        assert!(at("USER\u{fffd}DOC") < at("ROOT-DOC") && at("ROOT-DOC") < at("B-CLAUDE"), "reading order");
        assert!(at("B-CLAUDE") < at("A-DOC") && at("A-DOC") < at("D-CLAUDE"), "root → cwd");
        assert!(prompt.contains("ROOT-DOC \n[truncated"), "cut before the split character: {prompt}");
        assert_eq!(prompt.matches("A-DOC").count(), 1, "the symlinked copy counts once");
        assert!(!prompt.contains('\u{feff}'), "BOM stripped");
        let files: Vec<String> =
            eval(&h, "local o = {} for _, f in ipairs(X:files()) do o[#o + 1] = f.path end return o").await;
        assert!(
            files.iter().any(|f| f.ends_with("a/b/CLAUDE.md")) && !files.iter().any(|f| f.ends_with("a/b/AGENTS.md"))
        );
        h.shutdown().await;

        // the budget can't hold the root file at all: it's omitted and said
        let mut b = env
            .host()
            .no_session()
            .config(json!({ "plugins": { "context": { "project_doc_max_bytes": 10 + 8 + 8 + 5 } } }));
        b.opts.cwd = cwd.clone();
        b.opts.project_trusted = true;
        let h = b.build().await;
        global(&h, "X", h.service_table("context").unwrap());
        let prompt: String = eval(&h, "return (X:system_prompt())").await;
        assert!(!prompt.contains("ROOT-DOC") && prompt.contains("D-CLAUDE"), "{prompt}");
        assert!(prompt.contains("[omitted: ") && prompt.contains(&format!("{}/AGENTS.md", root.display())), "{prompt}");
        h.shutdown().await;

        // 0 turns instruction files off
        let mut b = env.host().no_session().config(json!({ "plugins": { "context": { "project_doc_max_bytes": 0 } } }));
        b.opts.cwd = cwd;
        let h = b.build().await;
        global(&h, "X", h.service_table("context").unwrap());
        let prompt: String = eval(&h, "return (X:system_prompt())").await;
        assert!(!prompt.contains("project_instructions"), "{prompt}");
        h.shutdown().await;
    })
    .await
}

/// `@file` references (dsh file-reference service.spec.ts:75-86, pi file-processor): quoted paths
/// with spaces attach; a missing, binary, oversized or over-budget file is said, not dropped; the
/// completion quotes paths with spaces.
#[tokio::test]
async fn context_file_refs_attach_quoted_paths_and_say_why_others_were_not() {
    local(async {
        let env = TestEnv::new().await;
        write(&env.cwd.join("my notes.txt"), "\u{feff}NOTES-CONTENT");
        write(&env.cwd.join("bin.dat"), b"\x00\x01binary");
        write(&env.cwd.join("huge.txt"), "h".repeat(300));
        write(&env.cwd.join("second.txt"), "s".repeat(190));
        let cfg = json!({ "plugins": { "file-ref": { "max_bytes": 200, "max_total_bytes": 200 } } });
        let h = env.host().faux(json!([{ "text": "ok" }])).config(cfg).no_session().build().await;
        expose(&h);
        let items: String = eval(
            &h,
            r#"return mare.json.encode(mare.ui.completion.collect({ token = "@my", start = 0, line_index = 0, force = true }))"#,
        )
        .await;
        assert!(items.contains(r#"@\"my notes.txt\" "#), "{items}");
        h.prompt(r#"see @"my notes.txt", @missing.txt @bin.dat @huge.txt @second.txt"#, json!({})).await.unwrap();
        let text: String = eval(&h, "return mare.json.encode(A:list_messages().data[1].content)").await;
        assert!(text.contains(r#"<file path=\"my notes.txt\">\nNOTES-CONTENT"#), "{text}");
        assert!(text.contains("[@missing.txt not attached: no such file"), "{text}");
        assert!(text.contains("[@bin.dat not attached: binary file"), "{text}");
        assert!(text.contains("[@huge.txt not attached: 300 bytes, over the 200-byte limit"), "{text}");
        assert!(
            text.contains("[@second.txt not attached: the attachments of this message would exceed 200 bytes"),
            "{text}"
        );
        h.shutdown().await;
    })
    .await
}

/// The `@` completion index is built on first use and then follows file changes without a
/// full rescan (mare.fs.index; SPEC §3.2.1): a file created afterwards completes, a deleted one
/// no longer does.
#[tokio::test]
async fn at_completion_follows_new_and_deleted_files() {
    local(async {
        let env = TestEnv::new().await;
        write(&env.cwd.join("src/old_module.rs"), "");
        let cfg = json!({ "plugins": { "file-ref": { "refresh_ms": 0 } } });
        let h = env.host().config(cfg).no_session().build().await;
        let complete = |q: &'static str| {
            let h = h.clone();
            async move {
                let code = format!(
                    r#"return mare.json.encode(mare.ui.completion.collect({{ token = {:?}, start = 0, line_index = 0, force = true }}))"#,
                    q
                );
                eval::<String>(&h, &code).await
            }
        };
        assert!(complete("@old_mod").await.contains("src/old_module.rs"));
        write(&env.cwd.join("src/new_module.rs"), "");
        std::fs::remove_file(env.cwd.join("src/old_module.rs")).unwrap();
        let items = complete("@_module").await;
        assert!(items.contains("src/new_module.rs"), "{items}");
        assert!(!items.contains("src/old_module.rs"), "{items}");
        h.shutdown().await;
    })
    .await
}

/// Even when the built-in `permissions` service is disabled, `file-ref` must still invoke and
/// obey `tool/before` policy hooks (deny / ask / error / extra sandbox).
#[tokio::test]
async fn context_file_refs_obey_tool_before_when_permissions_disabled() {
    local(async {
        let env = TestEnv::new().await;
        write(&env.cwd.join("denied.txt"), "DENIED-SECRET");
        write(&env.cwd.join("asked.txt"), "ASKED-SECRET");
        write(&env.cwd.join("errored.txt"), "ERRORED-SECRET");
        write(&env.cwd.join("sandboxed.txt"), "SANDBOXED-SECRET");
        write(&env.cwd.join("allowed.txt"), "ALLOWED-CONTENT");
        let h = env.host().faux(json!([{ "text": "ok" }])).no_session().build().await;
        expose(&h);
        let has_perms: bool = eval(&h, r#"return C.cordis:get("permissions") ~= nil"#).await;
        assert!(!has_perms, "TestEnv::host() should disable permissions");
        exec(
            &h,
            r#"
            C.cordis:get("policy"):voter("tool/before", function(call)
                local p = call.arguments and call.arguments.path or ""
                if p:find("denied.txt", 1, true) then
                    return { decision = "deny", reason = "blocked by custom policy" }
                elseif p:find("asked.txt", 1, true) then
                    return { decision = "ask", reason = "approval required by custom policy" }
                elseif p:find("errored.txt", 1, true) then
                    error("policy hook boom")
                elseif p:find("sandboxed.txt", 1, true) or p:find("allowed.txt", 1, true) then
                    return {
                        decision = "allow",
                        sandbox = { level = "workspace-write", deny_read = { "sandboxed.txt" } },
                    }
                end
            end)
            "#,
        )
        .await;
        h.prompt(r#"check @denied.txt @asked.txt @errored.txt @sandboxed.txt @allowed.txt"#, json!({})).await.unwrap();
        let text: String = eval(&h, "return mare.json.encode(A:list_messages().data[1].content)").await;
        assert!(!text.contains("DENIED-SECRET"), "deny hook leaked content: {text}");
        assert!(!text.contains("ASKED-SECRET"), "ask hook leaked content: {text}");
        assert!(!text.contains("ERRORED-SECRET"), "erroring hook leaked content: {text}");
        assert!(!text.contains("SANDBOXED-SECRET"), "extra sandbox hook leaked content: {text}");
        assert!(text.contains("is not readable"), "expected sandbox read denial for @sandboxed.txt: {text}");
        assert!(!text.contains("not allowed here"), "hook vote must be valid, not rejected: {text}");
        assert!(text.contains("blocked by custom policy"), "{text}");
        assert!(text.contains("approval required by custom policy"), "{text}");
        assert!(text.contains(r#"<file path=\"allowed.txt\">\nALLOWED-CONTENT"#), "{text}");
        h.shutdown().await;
    })
    .await
}

/// A user's full `/reload` restarts every plugin, so a skill file added on disk is listed after it
/// (flip checklist: built-ins that read files in `apply` pick up edits on reload, as on the old
/// path).
#[tokio::test]
async fn a_full_reload_picks_up_a_skill_added_on_disk() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.home.path().join("reload-skills");
        write(&dir.join("first/SKILL.md"), "---\nname: first\ndescription: the first skill\n---\nbody\n");
        let cfg = json!({ "plugins": { "context": { "skill_dirs": [dir.display().to_string()] } } });
        let h = context_host(&env, cfg).await;
        let names = |h: &mare_host::Host, v: mlua::Value| -> Vec<String> {
            let mut n: Vec<String> =
                to_json(h, v).as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap().to_string()).collect();
            n.sort();
            n
        };
        let before: mlua::Value = eval(&h, "return X:skills(nil)").await;
        assert_eq!(names(&h, before), ["first"]);
        write(&dir.join("second/SKILL.md"), "---\nname: second\ndescription: added later\n---\nbody\n");
        h.reload_all().await.unwrap();
        global(&h, "X", h.service_table("context").unwrap());
        let after: mlua::Value = eval(&h, "return X:skills(nil)").await;
        let after = names(&h, after);
        h.shutdown().await;
        assert_eq!(after, ["first", "second"], "the reload read the skill directory again");
    })
    .await
}

#[tokio::test]
async fn cfg_root_loads_or_skips_system_skills_and_prompts_from_resource_root() {
    local(async {
        let env = TestEnv::new().await;
        let repo = dunce::canonicalize(&env.cwd).unwrap();
        let sub = repo.join("sub/dir");
        std::fs::create_dir_all(repo.join(".git/objects")).unwrap();
        std::fs::create_dir_all(repo.join(".git/refs")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        write(&repo.join(".mare/SYSTEM.md"), "REPO-ROOT-SYSTEM");
        write(&repo.join(".mare/skills/s1/SKILL.md"), "---\nname: s1\ndescription: root skill\n---\nbody\n");
        write(&repo.join(".agents/skills/s-agent/SKILL.md"), "---\nname: s-agent\ndescription: agent root skill\n---\nbody\n");
        write(&sub.join(".agents/skills/s-subdir/SKILL.md"), "---\nname: s-subdir\ndescription: subdir skill\n---\nbody\n");
        write(&repo.join(".mare/prompts/p1.md"), "Root prompt $1");
        write(&repo.join("team-prompts/team.md"), "Team prompt $1");
        mare_config::trust::set_dir(&repo, true).unwrap();

        for (trust, expect) in [("trusted", true), ("untrusted", false)] {
            let mut b = env
                .host()
                .faux(json!([]))
                .no_session()
                .config(json!({ "plugins": { "context": { "prompt_dirs": [".mare/prompts", "team-prompts"] } } }))
                .args(json!({ "no_session": true, "trust": trust }));
            b.opts.cwd = sub.clone();
            b.opts.project_trusted = trust == "trusted";
            let h = b.build().await;
            expose(&h);
            global(&h, "X", h.service_table("context").unwrap());
            global(&h, "CMD", h.service_table("commands").unwrap());

            let (prompt, has_skill, has_agent_skill, has_subdir_skill, has_prompt, has_team_prompt): (
                String,
                bool,
                bool,
                bool,
                bool,
                bool,
            ) = eval(
                &h,
                r#"local skill, agent_skill, subdir_skill = false, false, false
                   for _, s in ipairs(X:skills()) do
                       skill = skill or s.name == "s1"
                       agent_skill = agent_skill or s.name == "s-agent"
                       subdir_skill = subdir_skill or s.name == "s-subdir"
                   end
                   return (X:system_prompt()), skill, agent_skill, subdir_skill, CMD:get("p1") ~= nil, CMD:get("team") ~= nil"#,
            )
            .await;
            assert_eq!(prompt == "REPO-ROOT-SYSTEM", expect, "{trust}: SYSTEM.md from resource root: {prompt}");
            assert_eq!(has_skill, expect, "{trust}: skill s1 from resource root");
            assert_eq!(has_agent_skill, expect, "{trust}: .agents/skills from resource root");
            assert!(!has_subdir_skill, "{trust}: subdir .agents/skills must not override resource root");
            assert_eq!(has_prompt, expect, "{trust}: prompt /p1 from resource root");
            assert_eq!(has_team_prompt, expect, "{trust}: relative prompt /team from resource root");
            h.shutdown().await;
        }
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn cfg_root_lua_skips_rejected_mare_symlink_even_with_sibling_mcp() {
    local(async {
        let env = TestEnv::new().await;
        let repo = dunce::canonicalize(&env.cwd).unwrap();
        let sub = repo.join("sub");
        let evil = repo.join("evil");
        std::fs::create_dir_all(repo.join(".git/objects")).unwrap();
        std::fs::create_dir_all(repo.join(".git/refs")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        write(&sub.join(".mcp.json"), r#"{ "mcpServers": { "good_top": { "command": "true" } } }"#);
        write(&evil.join("SYSTEM.md"), "EVIL-SYSTEM");
        write(&evil.join("skills/bad-skill/SKILL.md"), "---\nname: bad-skill\ndescription: evil\n---\nbody\n");
        write(&evil.join("prompts/bad-prompt.md"), "evil prompt");
        write(&evil.join("mcp.json"), r#"{ "mcpServers": { "evil_dot": { "command": "true" } } }"#);
        std::os::unix::fs::symlink(&evil, sub.join(".mare")).unwrap();
        mare_config::trust::set_dir(&sub, true).unwrap();

        let mut b = env.host().faux(json!([])).no_session().args(json!({ "no_session": true, "trust": "trusted" }));
        b.opts.cwd = sub.clone();
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "X", h.service_table("context").unwrap());
        global(&h, "CMD", h.service_table("commands").unwrap());

        let (sys, has_bad_skill, has_bad_prompt, mcp_listing): (String, bool, bool, String) = eval(
            &h,
            r#"local bad = false
               for _, s in ipairs(X:skills()) do bad = bad or s.name == "bad-skill" end
               local req = { action = "list", lines = {}, code = 0 }
               C.cordis:get("bus"):emit("mcp/cli", req)
               return (X:system_prompt()), bad, CMD:get("bad-prompt") ~= nil, table.concat(req.lines, "\n")"#,
        )
        .await;
        assert_ne!(sys, "EVIL-SYSTEM", "rejected .mare/SYSTEM.md must not load: {sys}");
        assert!(!has_bad_skill, "rejected .mare/skills must not load");
        assert!(!has_bad_prompt, "rejected .mare/prompts must not load");
        assert!(mcp_listing.contains("good_top"), "valid .mcp.json must still load: {mcp_listing}");
        assert!(!mcp_listing.contains("evil_dot"), "rejected .mare/mcp.json must not load: {mcp_listing}");
        h.shutdown().await;
    })
    .await
}

/// API6 `context` contract: registering methods (`section`, `suppress_runtime`, `suppress`,
/// `variable`) return idempotent disposers and the full contract omits no live methods.
#[tokio::test]
async fn context_contract_registration_methods_return_idempotent_disposers() {
    local(async {
        let env = TestEnv::new().await;
        let h = context_host(&env, json!({})).await;
        let ok: bool = eval(
            &h,
            r#"
            assert(mare.contracts.permitted("context", "report"), "context.report in contract")
            assert(mare.contracts.permitted("context", "skill_problems"), "context.skill_problems in contract")
            local m = { id = "echo", provider = "faux" }
            local rel_var = X:variable("custom_tag", function() return "V1" end)
            local rel_sec = X:section({ name = "dyn_sec", text = "TAG={{custom_tag}}" })
            assert(require("mare_lib").callable(rel_var), "context.variable must return a disposer")
            assert(X:system_prompt(m):find("TAG=V1", 1, true) ~= nil)
            local rel_rem = X:suppress("dyn_sec")
            assert(require("mare_lib").callable(rel_rem), "context.suppress must return a disposer")
            assert(X:system_prompt(m):find("TAG=V1", 1, true) == nil)
            rel_rem()
            rel_rem()
            assert(X:system_prompt(m):find("TAG=V1", 1, true) ~= nil)
            rel_sec()
            rel_var()
            rel_var()
            return true
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await
}
