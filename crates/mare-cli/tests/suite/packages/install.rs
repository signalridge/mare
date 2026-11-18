//! Declaring and installing packages: specs, imports, locks, reload and loaded content.

use super::*;

#[tokio::test]
async fn missing_packages_install_at_startup_at_the_matching_tag_lock_and_load() {
    local(async {
        let env = TestEnv::new().await;
        let repo = package_repo("hello", None, "v1.2.0");
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                "mare.setup {{ model = \"faux/echo\" }}\nmare.packages {{ {{ \"me/hello\", url = {:?}, version = \"^1\" }} }}\n",
                repo.path().to_string_lossy()
            ),
        )
        .unwrap();
        let h = env.host().user_config(false).build().await;
        let loaded: bool = eval(&h, "return mare.g.hello == true").await;
        assert!(loaded, "the installed package's plugin loads");
        let lock: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(env.config_dir().join("mare-lock.json")).unwrap()).unwrap();
        let tag_commit = String::from_utf8(
            fixture_git(repo.path()).args(["rev-parse", "v1.2.0^{commit}"]).output().unwrap().stdout,
        )
        .unwrap();
        assert_eq!(lock["packages"]["me/hello"]["commit"], tag_commit.trim(), "{lock}");
        assert_eq!(lock["packages"]["me/hello"]["rev"], "version:^1");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_package_needing_a_newer_mare_is_not_loaded_and_says_why() {
    local(async {
        let env = TestEnv::new().await;
        let repo = package_repo("future", Some("requires = \">=99.0\"\n"), "v1.0.0");
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!("mare.packages {{ {{ \"me/future\", url = {:?} }} }}\n", repo.path().to_string_lossy()),
        )
        .unwrap();
        let mut b = env.host().user_config(false);
        b.opts.config = json!({ "model": "faux/echo" });
        // SPEC §3.3: reported clearly and the first request is blocked — mare still starts, so
        // /pkg and /reload can repair it
        let h = mare_host::Host::new(b.opts).await.expect("startup must not refuse an unavailable package");
        let problem = blocked_reason(&h).await.expect("requests are blocked");
        assert!(problem.contains("me/future") && problem.contains("needs mare >=99.0"), "{problem}");
        assert!(problem.contains("/pkg"), "{problem}");
        assert!(h.kernel.problems().iter().any(|p| p.contains("me/future")), "{:?}", h.kernel.problems());
        let prompt = h.prompt("hello", json!({})).await.unwrap();
        assert!(prompt.to_string().contains("required packages unavailable"), "{prompt}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn declarations_normalize_like_lazy_nvim() {
    local(async {
        let env = TestEnv::new().await;
        let cfg_dir = env.config_dir();
        std::fs::create_dir_all(cfg_dir.join("lua/packages")).unwrap();
        std::fs::write(cfg_dir.join("lua/packages/extra.lua"), "return { \"e/five\" }\n").unwrap();
        std::fs::write(
            cfg_dir.join("init.lua"),
            r#"
mare.packages {
  "a/one:sub",
  { "b/two", enabled = function() return false end },
  { "c/three", dependencies = { "d/four" }, opts = { three = { k = 1, keep = true } } },
  { "c/three", version = "^2", opts = { three = { extra = 1 } } },
  { dir = "~/code/localplug" },
  { import = "packages" },
  { "corp@git.example.com:g/sub/tool.git", dependencies = { "ops@git.example.com:g/lib.git" } },
}
mare.plugin("three", { k = 2 })
"#,
        )
        .unwrap();
        let cfg = mare_plugin::config_load::load(&env.cwd, false).await.unwrap();
        let specs = mare_pkg::specs(&cfg.value);
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "a/one",
                "d/four",
                "c/three",
                "localplug",
                "e/five",
                "ops@git.example.com:g/lib.git",
                "corp@git.example.com:g/sub/tool.git"
            ],
            "b/two disabled; dependency first; scp addresses keep their colon (not `repo:subdir`)"
        );
        assert_eq!(specs[6].url, "corp@git.example.com:g/sub/tool.git");
        assert_eq!(specs[6].subdir, None);
        assert_eq!(specs[0].subdir.as_deref(), Some("sub"));
        assert_eq!(specs[2].target, mare_pkg::Target::Version("^2".into()), "a repeated declaration merges");
        assert!(specs[3].dir.as_ref().unwrap().ends_with("code/localplug"));
        // package opts sit under the plugin's options; mare.plugin wins
        let three = &cfg.value["plugins"]["three"];
        assert_eq!(three["k"], 2, "{three}");
        assert_eq!(three["keep"], true);
    })
    .await
}

#[tokio::test]
async fn repeated_declarations_merge_last_write_wins_and_disabled_or_optional_ones_stay_out() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
-- G1: a dotted write to a table option goes to the user's config, never to the default
local DEFAULT_URL = mare.options.pkg.default.url_format
mare.o.pkg.url_format = "https://git.example.com/%s.git"
mare.o.pkg.timeout = 5
assert(mare.options.pkg.default.url_format == DEFAULT_URL, "the default was changed")
assert(mare.o.pkg.concurrency == mare.options.pkg.default.concurrency, "unset fields read the default")
mare.o.copy.always_full = true
mare.packages {
  { "a/one", only = { "p1" }, dependencies = { "d/one" }, opts_extend = { "one.list" },
    opts = { one = { k = 1, list = { "x" }, deep = { a = 1 } } } },
  { "a/one", only = { "p2" }, dependencies = { "d/two" }, version = "^2",
    opts = { one = { k = 2, list = { "y" }, deep = { b = 2 } } } },
  { "a/one", opts = function(pkg, o) o.one.by = pkg.name end },
  { "b/off", enabled = false, dependencies = { "d/three" }, opts = { off = { v = 1 } } },
  { "c/maybe", optional = true },
  { "e/both", optional = true, opts = { both = { o = 1 } } },
  "e/both",
  { "f/plain", name = "Plain", config = true, init = function() end },
}
mare.plugin("one", { mine = true })
"#,
        )
        .unwrap();
        let cfg = mare_plugin::config_load::load(&env.cwd, false).await.unwrap();
        assert!(!cfg.warnings.iter().any(|w| w.contains("option")), "no unknown-option warnings: {:?}", cfg.warnings);
        assert_eq!(cfg.value["pkg"], json!({ "url_format": "https://git.example.com/%s.git", "timeout": 5 }));
        assert_eq!(cfg.value["copy"]["always_full"], true);
        let specs = mare_pkg::specs(&cfg.value);
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["d/one", "d/two", "a/one", "e/both", "f/plain"],
            "disabled, its dependency and optional-only dropped"
        );
        let one = &specs[2];
        assert_eq!(one.url, "https://git.example.com/a/one.git", "mare.o.pkg.url_format applies");
        assert_eq!(one.only.as_deref(), Some(&["p1".to_string(), "p2".to_string()][..]), "only is merged");
        assert_eq!(one.dependencies, ["d/one", "d/two"], "dependencies are merged");
        assert_eq!(one.target, mare_pkg::Target::Version("^2".into()));
        assert_eq!(specs[4].display.as_deref(), Some("Plain"), "name next to the source is only shown");
        // opts: the last write wins (lazy Util.merge), opts_extend appends, a function transforms
        let p = &cfg.value["plugins"]["one"];
        assert_eq!(p["k"], 2, "{p}");
        assert_eq!(p["list"], json!(["x", "y"]));
        assert_eq!(p["deep"], json!({ "a": 1, "b": 2 }));
        assert_eq!(p["by"], "a/one");
        assert_eq!(p["mine"], true, "mare.plugin still wins over package opts");
        assert_eq!(cfg.value["plugins"]["both"]["o"], 1, "declared elsewhere too: the optional one counts");
        assert!(cfg.value["plugins"].get("off").is_none(), "a disabled package's opts stay out");
        let off: Vec<String> = mare_pkg::disabled_specs(&cfg.value).into_iter().map(|s| s.name).collect();
        assert_eq!(off, ["b/off", "d/three"], "listed (and kept in the lock), not installed");
    })
    .await
}

#[tokio::test]
async fn imports_read_modules_once_and_refuse_cycles_and_deep_nesting() {
    local(async {
        let env = TestEnv::new().await;
        let lua_dir = env.config_dir().join("lua");
        for (rel, body) in [
            ("packages/init.lua", "return { \"i/init\" }"),
            ("packages/a.lua", "return { \"i/a\", { import = \"packages.sub\" } }"),
            ("packages/sub/init.lua", "return { \"i/sub\", { import = \"packages\" } }"),
            ("off.lua", "return { \"i/off\" }"),
            ("empty/README", "nothing here"),
        ] {
            let p = lua_dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        // a chain d1 → d2 → … → d20
        for i in 1..=20 {
            std::fs::write(
                lua_dir.join(format!("d{i}.lua")),
                format!("return {{ \"c/d{i}\", {{ import = \"d{}\" }} }}", i + 1),
            )
            .unwrap();
        }
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"mare.packages {
  { import = "packages" },
  { import = "packages" },
  { import = "off", enabled = function() return false end },
  { import = "empty" },
  { import = "d1" },
}"#,
        )
        .unwrap();
        let cfg = mare_plugin::config_load::load(&env.cwd, false).await.unwrap();
        let names: Vec<String> = mare_pkg::specs(&cfg.value).into_iter().map(|s| s.name).collect();
        assert_eq!(&names[..3], ["i/init", "i/a", "i/sub"], "{names:?}");
        assert!(!names.iter().any(|n| n == "i/off"), "an import with enabled = false is skipped");
        assert_eq!(names.iter().filter(|n| n.starts_with("c/d")).count(), 16, "{names:?}");
        let w = cfg.warnings.join("\n");
        assert!(w.contains("import cycle packages → packages.sub → packages"), "{w}");
        assert!(w.contains("import empty found no package declarations"), "{w}");
        assert!(w.contains("nested more than 16 deep"), "{w}");
    })
    .await
}

#[tokio::test]
async fn reload_installs_new_packages_unloads_removed_ones_and_runs_config_again() {
    local(async {
        let env = TestEnv::new().await;
        let alpha = package_repo("alpha", None, "v1.0.0");
        let beta = package_repo("beta", None, "v1.0.0");
        std::fs::create_dir_all(env.config_dir()).unwrap();
        let init = |body: String| std::fs::write(env.config_dir().join("init.lua"), body).unwrap();
        init(format!(
            r#"mare.setup {{ model = "faux/echo" }}
mare.packages {{
  {{ "me/alpha", url = {:?},
     init = function(pkg) mare.g.init_before_apply = (mare.g.alpha == nil) end,
     config = function(pkg, opts) mare.g.config_runs = (mare.g.config_runs or 0) + 1 end }},
  {{ "me/broken", url = {:?}, enabled = false, config = function() mare.g.broken_config = true end }},
}}
"#,
            alpha.path().to_string_lossy(),
            alpha.path().join("missing").to_string_lossy()
        ));
        let mut b = env.host().user_config(false);
        b.opts.config = json!({ "model": "faux/echo" });
        let h = mare_host::Host::new(b.opts).await.unwrap();
        assert!(crate::common::plugin_active(&h.kernel, "alpha"));
        let (before, runs, broken): (bool, i64, bool) =
            eval(&h, "return mare.g.init_before_apply, mare.g.config_runs, mare.g.broken_config == true").await;
        assert!(before, "init runs before the package's plugins load");
        assert_eq!(runs, 1);
        assert!(!broken, "config() of a disabled package doesn't run");
        // init.lua now declares beta instead of alpha: /reload installs beta, unloads alpha
        init(format!(
            r#"mare.setup {{ model = "faux/echo" }}
mare.packages {{
  {{ "me/beta", url = {:?}, config = function() mare.g.config_runs = (mare.g.config_runs or 0) + 1 end }},
}}
"#,
            beta.path().to_string_lossy()
        ));
        let (added, removed): (Vec<String>, Vec<String>) =
            eval(&h, "local r = mare.reload(); return r.added, r.removed").await;
        assert_eq!(added, ["beta"]);
        assert_eq!(removed, ["alpha"]);
        assert!(crate::common::plugin_active(&h.kernel, "beta") && !crate::common::plugin_active(&h.kernel, "alpha"));
        let runs: i64 = eval(&h, "return mare.g.config_runs").await;
        assert_eq!(runs, 2, "packages' config() runs again after the reload");
        let lock = mare_pkg::read_lock().unwrap();
        assert!(lock.packages.contains_key("me/beta"));
        h.shutdown().await;
    })
    .await
}

/// SPEC §3.3 part two: a package's `skills/`, `prompts/`, `themes/` and `types/` are loaded
/// besides its `plugins/` — skills and prompt templates by context (the user's own win on a
/// name), themes by theme-default (`flavor = "<name>"`), types mirrored for LuaLS.
#[tokio::test]
async fn package_skills_prompts_themes_and_types_are_loaded() {
    local(async {
        let env = TestEnv::new().await;
        let repo = tempfile::tempdir().unwrap();
        let r = repo.path();
        let put = |rel: &str, text: &str| {
            std::fs::create_dir_all(r.join(rel).parent().unwrap()).unwrap();
            std::fs::write(r.join(rel), text).unwrap();
        };
        put("skills/pkg-skill/SKILL.md", "---\nname: pkg-skill\ndescription: from a package\n---\nbody\n");
        put("skills/shadowed/SKILL.md", "---\nname: shadowed\ndescription: the package's\n---\n");
        put("prompts/pkgprompt.md", "package prompt $1\n");
        put("themes/pkgstyles.lua", "return { MareBorderSearch = { fg = '#123456' } }\n");
        put("themes/pkgpal.lua", "return { base = 'light', palette = { accent2 = '#0000aa' } }\n");
        put("types/pkg.lua", "---@meta\n---@class PkgThing\n");
        git(r, &["init", "-q", "-b", "main"]);
        git(r, &["add", "-A"]);
        git(r, &["commit", "-q", "-m", "content"]);
        let user_skill = env.config_dir().join("skills/shadowed/SKILL.md");
        std::fs::create_dir_all(user_skill.parent().unwrap()).unwrap();
        std::fs::write(&user_skill, "---\nname: shadowed\ndescription: the user's\n---\n").unwrap();
        // the user's skill directory (absolute: `~/.config/mare/skills` is outside MARE_HOME)
        let user_skills = env.config_dir().join("skills").to_string_lossy().into_owned();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                "mare.setup {{ model = 'faux/echo', flavor = 'pkgstyles' }}\nmare.plugin('context', {{ skill_dirs = {{ {user_skills:?} }} }})\nmare.packages {{ {{ 'me/content', url = {:?} }} }}\n",
                format!("file://{}", r.display())
            ),
        )
        .unwrap();
        let h = env.host().user_config(false).no_session().build().await;
        global(&h, "X", h.service_table("context").unwrap());
        let (skill, shadowed, prompt, border): (bool, String, bool, String) = eval(
            &h,
            r#"local skill, shadowed = false, nil
               for _, s in ipairs(X:skills()) do
                 if s.name == "pkg-skill" then skill = true end
                 if s.name == "shadowed" then shadowed = s.description end
               end
               local prompt = false
               for _, t in ipairs(X:templates()) do prompt = prompt or t.name == "pkgprompt" end
               return skill, shadowed, prompt, tostring((mare.ui.style("MareBorderSearch") or {}).fg)"#,
        )
        .await;
        assert!(skill, "the package's skill is listed");
        assert_eq!(shadowed, "the user's", "the user's skill shadows the package's");
        assert!(prompt, "the package's prompt template is listed");
        assert_eq!(border.to_lowercase(), "#123456", "the package's theme is the chosen flavor");
        // a palette theme: the built-in light palette with the package's accent2
        exec(&h, "mare.o.flavor = 'pkgpal'").await;
        h.kernel.emit_json("option/changed", json!({ "name": "flavor", "value": "pkgpal" })).await;
        let border: String = eval(&h, "return tostring((mare.ui.style('MareBorderSearch') or {}).fg)").await;
        assert_eq!(border.to_lowercase(), "#0000aa", "palette theme");
        let types = mare_pkg::types_dir();
        assert!(std::fs::read_dir(&types).unwrap().flatten().any(|d| d.path().join("pkg.lua").exists()), "{types:?}");
        h.shutdown().await;
    })
    .await
}

/// `--no-user-plugins` loads no package, so none of a package's content either: `mare.pkg.dirs`
/// is empty and context lists no package skill or prompt.
#[tokio::test]
async fn no_user_plugins_loads_no_package_content() {
    local(async {
        let env = TestEnv::new().await;
        let repo = tempfile::tempdir().unwrap();
        let r = repo.path();
        let put = |rel: &str, text: &str| {
            std::fs::create_dir_all(r.join(rel).parent().unwrap()).unwrap();
            std::fs::write(r.join(rel), text).unwrap();
        };
        put("skills/pkg-skill/SKILL.md", "---\nname: pkg-skill\ndescription: from a package\n---\nbody\n");
        put("prompts/pkgprompt.md", "package prompt $1\n");
        git(r, &["init", "-q", "-b", "main"]);
        git(r, &["add", "-A"]);
        git(r, &["commit", "-q", "-m", "content"]);
        let pkgs = json!({ "packages": [{ "name": "me/content", "url": format!("file://{}", r.display()) }] });
        mare_pkg::sync(&pkgs, &mut |_| ()).unwrap();
        // the test host runs with no_user_plugins (the --no-user-plugins of the CLI)
        let h = env.host().config(pkgs).no_session().build().await;
        global(&h, "X", h.service_table("context").unwrap());
        let (flag, dirs, skill, prompt): (bool, i64, bool, bool) = eval(
            &h,
            r#"local skill, prompt = false, false
               for _, s in ipairs(X:skills()) do skill = skill or s.name == "pkg-skill" end
               for _, t in ipairs(X:templates()) do prompt = prompt or t.name == "pkgprompt" end
               return mare.no_user_plugins, #mare.pkg.dirs("skills") + #mare.pkg.dirs("prompts")
                 + #mare.pkg.dirs("themes") + #mare.pkg.dirs("types"), skill, prompt"#,
        )
        .await;
        assert!(flag, "the flag reaches Lua");
        assert_eq!(dirs, 0, "no package directory");
        assert!(!skill && !prompt, "no package skill or prompt");
        // the same package without the flag: its directories are there (the guard is the flag)
        let n: i64 = eval(&h, r#"mare.no_user_plugins = false return #mare.pkg.dirs("skills")"#).await;
        assert_eq!(n, 1);
        h.shutdown().await;
    })
    .await
}

/// SPEC §3.3 lock: an entry carries the checkout's content hash; `restore` and startup verify it
/// (a mismatch is a clear error), an older lock without one is accepted.
#[tokio::test]
async fn lock_content_hash_is_recorded_and_verified_by_restore_and_at_startup() {
    local(async {
        let _env = TestEnv::new().await;
        let repo = package_repo("hashed", None, "v1.0.0");
        let cfg = json!({ "packages": [{ "name": "me/hashed", "url": repo.path() }] });
        mare_pkg::sync(&cfg, &mut |_| ()).unwrap();
        let lock_path = mare_shared::paths::lock_file();
        let read =
            || -> serde_json::Value { serde_json::from_str(&std::fs::read_to_string(&lock_path).unwrap()).unwrap() };
        let hash = read()["packages"]["me/hashed"]["hash"].as_str().unwrap().to_string();
        assert!(hash.starts_with("sha256:") && hash.len() == 7 + 64, "{hash}");
        assert!(mare_pkg::problems(&cfg).is_empty(), "{:?}", mare_pkg::problems(&cfg));
        mare_pkg::restore(&cfg, &mut |_| ()).unwrap();
        // a lock whose hash no longer matches the (unchanged per git) checkout
        let mut lock = read();
        lock["packages"]["me/hashed"]["hash"] = json!(format!("sha256:{}", "0".repeat(64)));
        std::fs::write(&lock_path, lock.to_string()).unwrap();
        let problems = mare_pkg::problems(&cfg).join("\n");
        assert!(problems.contains("me/hashed") && problems.contains("content hash mismatch"), "{problems}");
        let err = mare_pkg::restore(&cfg, &mut |_| ()).unwrap_err().to_string();
        assert!(err.contains("content hash mismatch"), "{err}");
        let err = mare_pkg::sync(&cfg, &mut |_| ()).unwrap_err().to_string();
        assert!(err.contains("content hash mismatch"), "sync never re-locks over a mismatch: {err}");
        // an older lock without a hash: accepted, nothing reported
        lock["packages"]["me/hashed"].as_object_mut().unwrap().remove("hash");
        std::fs::write(&lock_path, lock.to_string()).unwrap();
        assert!(mare_pkg::problems(&cfg).is_empty(), "{:?}", mare_pkg::problems(&cfg));
        mare_pkg::restore(&cfg, &mut |_| ()).unwrap();
        // local edits are flagged elsewhere, not reported as a hash mismatch
        mare_pkg::sync(&cfg, &mut |_| ()).unwrap();
        assert!(read()["packages"]["me/hashed"]["hash"].is_string(), "sync adds the hash to an older entry");
        let checkout = mare_pkg::checkout_dir(&repo.path().to_string_lossy());
        std::fs::write(checkout.join("plugins/hashed/init.lua"), "return { name = 'hashed' }\n").unwrap();
        assert!(mare_pkg::problems(&cfg).is_empty(), "{:?}", mare_pkg::problems(&cfg));
    })
    .await
}

/// A host with `me/review` (a package whose plugin is named like the built-in `review`) installed.
async fn review_package_host(env: &TestEnv, pkg: &str, repo: &Path) -> std::sync::Arc<mare_host::Host> {
    std::fs::create_dir_all(env.config_dir()).unwrap();
    std::fs::write(
        env.config_dir().join("init.lua"),
        format!("mare.packages {{ {{ \"{pkg}\", url = {:?} }} }}\n", repo.to_string_lossy()),
    )
    .unwrap();
    let mut b = env.host().user_config(false).no_session();
    b.opts.config = json!({ "model": "faux/echo" });
    let h = mare_host::Host::new(b.opts).await.unwrap();
    // the built-in `review` is `startup = "deferred"` (CK-2 §13): wait for it as build() does
    h.kernel.wait_deferred().await.unwrap();
    h
}

/// SPEC §3.2 (user decision C9): a package plugin named like a built-in needs `override = true`
/// too; refused, it is a warning (the built-in stays, even though it is a package plugin), with
/// it the package plugin wins.
#[tokio::test]
async fn a_package_plugin_colliding_with_a_builtin_needs_override() {
    local(async {
        let env = TestEnv::new().await;
        let repo = package_repo("review", None, "v1.0.0");
        let h = review_package_host(&env, "me/review", repo.path()).await;
        let (_, origin, active) = h.kernel.plugin_status().into_iter().find(|p| p.0 == "review").unwrap();
        assert_eq!((origin.as_str(), active), ("builtin", true), "the built-in stays");
        assert!(!eval::<bool>(&h, "return mare.g.review == true").await, "the package plugin didn't run");
        let warnings = h.plugin_warnings();
        assert!(warnings.len() == 1 && warnings[0].contains("built-in `review`"), "{warnings:?}");
        assert!(warnings[0].contains("override = true") && warnings[0].contains("requests continue"), "{warnings:?}");
        assert_eq!(blocked_reason(&h).await, None, "a refused collision doesn't block");
        h.shutdown().await;

        // the same plugin with `override = true`
        let repo = package_repo("review", None, "v1.0.0");
        std::fs::write(
            repo.path().join("plugins/review/init.lua"),
            "return { name = 'review', cordis = true, override = true, apply = function() mare.g.review = true end }",
        )
        .unwrap();
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", "override"]);
        git(repo.path(), &["tag", "-f", "v1.0.0"]);
        let h = review_package_host(&env, "me/review2", repo.path()).await;
        let (_, origin, active) = h.kernel.plugin_status().into_iter().find(|p| p.0 == "review").unwrap();
        assert_eq!((origin.as_str(), active), ("package", true));
        assert!(eval::<bool>(&h, "return mare.g.review == true").await);
        assert_eq!(h.kernel.plugin_overrides().len(), 1);
        h.shutdown().await;
    })
    .await
}

#[test]
fn concurrent_pkg_processes_serialize_and_merge_lockfile() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();

    let r1 = package_repo("one", None, "v1.0.0");
    let r2 = package_repo("two", None, "v1.0.0");
    std::fs::write(
        cfg.join("init.lua"),
        format!(
            "mare.setup {{ model = \"faux/echo\" }}\nmare.packages {{\n  {{ \"me/one\", url = {:?}, branch = \"main\" }},\n  {{ \"me/two\", url = {:?}, branch = \"main\" }},\n}}\n",
            r1.path().to_string_lossy(),
            r2.path().to_string_lossy(),
        ),
    )
    .unwrap();

    let run_pkg =
        |args: &[&str]| mare_cmd().args(args).env("MARE_HOME", home.path()).current_dir(home.path()).output().unwrap();

    let init = run_pkg(&["pkg", "sync"]);
    assert!(init.status.success(), "{}", String::from_utf8_lossy(&init.stderr));

    // Advance both upstream repos.
    std::fs::write(r1.path().join("v2"), "2").unwrap();
    git(r1.path(), &["add", "v2"]);
    git(r1.path(), &["commit", "-q", "-m", "v2"]);
    std::fs::write(r2.path().join("v2"), "2").unwrap();
    git(r2.path(), &["add", "v2"]);
    git(r2.path(), &["commit", "-q", "-m", "v2"]);

    let rev_head = |p: &Path| {
        String::from_utf8(fixture_git(p).args(["rev-parse", "HEAD"]).output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_string()
    };
    let h1 = rev_head(r1.path());
    let h2 = rev_head(r2.path());

    // Spawn three concurrent `mare pkg upgrade` processes: two racing on `me/one`, one on `me/two`.
    let spawn = |pkg: &str| {
        mare_cmd()
            .args(["pkg", "upgrade", pkg])
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let c1a = spawn("me/one");
    let c1b = spawn("me/one");
    let c2 = spawn("me/two");

    for child in [c1a, c1b, c2] {
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "concurrent upgrade failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let lock: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(cfg.join("mare-lock.json")).unwrap()).unwrap();
    assert_eq!(lock["packages"]["me/one"]["commit"], h1, "{lock}");
    assert_eq!(lock["packages"]["me/two"]["commit"], h2, "{lock}");
}
