//! SPEC §3.3 packages (lazy.nvim style) and extras (LazyVim), §5.4.1 /rewind and /undo,
//! §3.6 `mare.g`, §5.2 lua-console (local-only commands).
#![cfg(unix)]

use crate::common::*;
use serde_json::json;
use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(ok.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&ok.stderr));
}

/// A package repo with one plugin `<plugin>` (sets `mare.g[plugin] = true` when applied),
/// optional manifest, tagged `tag`.
fn package_repo(plugin: &str, manifest: Option<&str>, tag: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("plugins").join(plugin);
    std::fs::create_dir_all(&p).unwrap();
    std::fs::write(
        p.join("init.lua"),
        format!("return {{ name = {plugin:?}, apply = function() mare.g[{plugin:?}] = true end }}\n"),
    )
    .unwrap();
    if let Some(m) = manifest {
        std::fs::write(d.path().join("mare-pkg.toml"), m).unwrap();
    }
    git(d.path(), &["init", "-q", "-b", "main"]);
    git(d.path(), &["add", "-A"]);
    git(d.path(), &["commit", "-q", "-m", "init"]);
    git(d.path(), &["tag", tag]);
    // a newer untagged commit: `version = "^1"` must stay on the tag
    std::fs::write(d.path().join("NEWER"), "x").unwrap();
    git(d.path(), &["add", "-A"]);
    git(d.path(), &["commit", "-q", "-m", "newer"]);
    d
}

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
            Command::new("git").args(["rev-parse", "v1.2.0^{commit}"]).current_dir(repo.path()).output().unwrap().stdout,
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
        let h = mare_host::Host::new(b.opts).await.unwrap();
        let problems = h.kernel.problems().join("\n");
        assert!(problems.contains("me/future not loaded: needs mare >=99.0"), "{problems}");
        let loaded: bool = eval(&h, "return mare.g.future == true").await;
        assert!(!loaded);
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

/// A fake extras catalog (the checkout of signalridge/mare-plugins) under this MARE_HOME.
fn catalog(home: &Path) {
    let root = home.join("data/packages/github.com/signalridge/mare-plugins");
    for (name, toml) in [
        (
            "rust",
            "category = \"lang\"\ndescription = \"Rust\"\nconflicts = [\"lang.alt\"]\n[packages]\nrequired = [\"someone/rust-tools\"]\n[recommended]\nroot = [\"Cargo.toml\"]\n",
        ),
        ("alt", "category = \"lang\"\ndescription = \"another Rust setup\"\n[recommended]\nroot = [\"Cargo.toml\"]\n"),
        ("docs", "category = \"tools\"\ndescription = \"docs\"\nversion = \"1.1.0\"\n"),
    ] {
        let d = root.join("plugins").join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("mare-pkg.toml"), toml).unwrap();
        std::fs::write(d.join("init.lua"), format!("return {{ name = {name:?} }}\n")).unwrap();
    }
    std::fs::write(d(&root, "plugins/docs/NEWS.md"), "## 1.1.0\n- docs got better\n").unwrap();
    std::fs::write(
        root.join("extras.toml"),
        "[renamed]\n\"lang.rusty\" = \"lang.rust\"\n[deprecated]\n\"tools.old\" = \"merged into tools.docs\"\n",
    )
    .unwrap();
}

fn d(root: &Path, rel: &str) -> std::path::PathBuf {
    root.join(rel)
}

#[tokio::test]
async fn extras_are_recommended_by_project_markers_never_conflicting_and_renames_migrate() {
    local(async {
        let env = TestEnv::new().await;
        catalog(env.home.path());
        std::fs::write(env.cwd.join("Cargo.toml"), "[package]\n").unwrap();
        // recommended by the project's marker file; nothing enabled yet
        let list = mare_pkg::extras(&env.cwd).unwrap();
        let get = |l: &[mare_pkg::Extra], n: &str| l.iter().find(|e| e.name == n).unwrap().clone();
        assert!(get(&list, "lang.rust").recommended && get(&list, "lang.alt").recommended);
        assert!(!get(&list, "tools.docs").recommended);
        // enabling one: a conflicting extra is neither recommended nor allowed
        mare_pkg::set_extra("lang.rust", true).unwrap();
        let list = mare_pkg::extras(&env.cwd).unwrap();
        assert!(get(&list, "lang.rust").enabled && !get(&list, "lang.alt").recommended);
        assert!(mare_pkg::set_extra("lang.alt", true).unwrap_err().to_string().contains("conflicts"));
        // enabled extras declare the catalog repo (only their plugins) and their required packages
        let specs = mare_pkg::specs(&json!({}));
        let repo = specs.iter().find(|s| s.name == mare_pkg::EXTRAS_REPO).unwrap();
        assert_eq!(repo.only.as_deref(), Some(&["rust".to_string()][..]));
        assert!(specs.iter().any(|s| s.name == "someone/rust-tools"));
        // an explicit `enabled = false` in init.lua wins
        let off = json!({ "packages": [{ "name": "someone/rust-tools", "enabled": false }] });
        assert!(!mare_pkg::specs(&off).iter().any(|s| s.name == "someone/rust-tools"));
        // the catalog's rename table migrates extras.json and writes it back
        std::fs::write(env.config_dir().join("extras.json"), r#"{"version":1,"extras":["lang.rusty","tools.old"]}"#)
            .unwrap();
        let notices = mare_pkg::migrate_extras().join("\n");
        assert!(
            notices.contains("lang.rusty is now lang.rust") && notices.contains("tools.old was removed"),
            "{notices}"
        );
        assert_eq!(mare_pkg::read_extras().unwrap().extras, ["lang.rust"]);
    })
    .await
}

#[tokio::test]
async fn news_is_shown_once_after_an_upgrade_and_not_on_a_fresh_install() {
    local(async {
        let env = TestEnv::new().await;
        catalog(env.home.path());
        mare_pkg::set_extra("tools.docs", true).unwrap();
        let h = env.host().no_session().build().await;
        global(&h, "P", h.service_table("pkg").unwrap());
        // fresh install: versions recorded, nothing shown
        let shown: Vec<String> = eval(&h, "return P:news(nil)").await;
        assert!(shown.is_empty(), "{shown:?}");
        // pretend both were older: their sections show once
        let state = env.home.path().join("state/news.json");
        let mut seen: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
        seen["seen"]["mare"] = json!("0.0.1");
        seen["seen"]["extra:tools.docs"] = json!("1.0.0");
        std::fs::write(&state, seen.to_string()).unwrap();
        let shown: Vec<String> = eval(&h, "return P:news(nil)").await;
        assert!(shown.iter().any(|s| s.starts_with("What's new in mare ")), "{shown:?}");
        assert!(shown.iter().any(|s| s == "What's new in tools.docs 1.1.0"), "{shown:?}");
        let again: Vec<String> = eval(&h, "return P:news(nil)").await;
        assert!(again.is_empty(), "shown once: {again:?}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn rewind_restores_files_to_before_a_turn_whatever_tool_wrote_them() {
    local(async {
        let env = TestEnv::new().await;
        let f = env.cwd.join("a.txt");
        std::fs::write(&f, "v1\n").unwrap();
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "C", h.service_table("changes").unwrap());
        let call = |name: &str, args: serde_json::Value| {
            mare_shared::lua::json_to_lua(
                h.lua(),
                &json!({ "id": format!("c-{name}"), "name": name, "arguments": args }),
            )
            .unwrap()
        };
        exec(&h, r#"mare.snapshot.begin_turn("t1")"#).await;
        global(&h, "R", call("read", json!({ "path": "a.txt" })));
        exec(&h, "T:execute(nil, R, {})").await;
        global(&h, "W", call("write", json!({ "path": "a.txt", "content": "v2\n" })));
        exec(&h, "T:execute(nil, W, {})").await;
        exec(&h, r#"mare.snapshot.begin_turn("t2")"#).await;
        global(&h, "W2", call("write", json!({ "path": "new.txt", "content": "made\n" })));
        exec(&h, "T:execute(nil, W2, {})").await;
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v2\n");
        let turns: usize = eval(&h, "return #C:turns(nil)").await;
        assert_eq!(turns, 2);
        // back to before t1: a.txt restored, the file created later removed
        let restored: usize = eval(&h, r#"return #C:rewind(nil, "t1", {}).restored"#).await;
        assert_eq!(restored, 2);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1\n");
        assert!(!env.cwd.join("new.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn undo_forks_before_the_nth_last_prompt_and_puts_it_back_in_the_editor() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "a" }, { "text": "b" }])).build().await;
        h.prompt("first prompt", json!({})).await.unwrap();
        h.prompt("second prompt", json!({})).await.unwrap();
        exec(&h, "mare.ui.set_editor = function(t) mare.g.editor = t end").await;
        global(&h, "CMD", h.service_table("commands").unwrap());
        exec(&h, r#"CMD:run(nil, "/undo")"#).await;
        wait_until(5, "/undo to put the prompt back", || {
            let h = h.clone();
            async move { eval::<Option<String>>(&h, "return mare.g.editor").await.as_deref() == Some("second prompt") }
        })
        .await;
        // the conversation now ends before the second prompt (the old branch stays in the tree)
        global(&h, "A", h.service_table("agent").unwrap());
        let last_user: String = eval(
            &h,
            r#"local last
               for _, m in ipairs(A:messages(nil)) do
                 if m.role == "user" then last = m.content[1].text end
               end
               return last"#,
        )
        .await;
        assert_eq!(last_user, "first prompt");
        exec(&h, r#"CMD:run(nil, "/undo 1")"#).await;
        wait_until(5, "/undo 1 to go back to the first prompt", || {
            let h = h.clone();
            async move { eval::<Option<String>>(&h, "return mare.g.editor").await.as_deref() == Some("first prompt") }
        })
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mare_g_survives_reload_and_hands_out_copies() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        exec(&h, r#"mare.g.counter = { n = 1, tags = { "a" } }"#).await;
        // a read is a copy: changing it doesn't change the stored value
        let n: i64 = eval(&h, r#"local c = mare.g.counter; c.n = 99; return mare.g.counter.n"#).await;
        assert_eq!(n, 1);
        // only plain data
        let bad: String = eval(&h, r#"local ok, e = pcall(function() mare.g.f = print end); return tostring(e)"#).await;
        assert!(bad.contains("only stores"), "{bad}");
        h.kernel.reload(None).await.unwrap();
        let after: i64 = eval(&h, "return mare.g.counter.n").await;
        assert_eq!(after, 1, "kept across /reload");
        h.shutdown().await;
    })
    .await
}

#[test]
fn local_only_commands_are_refused_over_rpc() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("lo.lua"),
        r#"return { name = "lo", optional = { "commands" }, apply = function(ctx)
  ctx.commands:register("secret", { local_only = true, run = function() mare.g.ran = true end })
end }"#,
    )
    .unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(std::io::BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({}), |_| json!(null));
    let r = c.call("command.run", json!({ "text": "/secret" }), |_| json!(null));
    assert!(r["error"]["message"].as_str().unwrap_or("").contains("only available in the terminal UI"), "{r}");
    // and /lua isn't even registered outside the TUI
    let r = c.call("command.run", json!({ "text": "/lua mare.g.x = 1" }), |_| json!(null));
    assert!(r.get("error").is_none(), "{r}");
    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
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
mare.o.pkg.url_format = "https://git.example.com/%s.git"
mare.o.pkg.timeout = 5
assert(mare.options.pkg.default.url_format == "https://github.com/%s.git", "the default was changed")
assert(mare.o.pkg.concurrency == 8, "unset fields read the default")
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
  {{ "me/broken", url = {:?}, config = function() mare.g.broken_config = true end }},
}}
"#,
            alpha.path().to_string_lossy(),
            alpha.path().join("missing").to_string_lossy()
        ));
        let mut b = env.host().user_config(false);
        b.opts.config = json!({ "model": "faux/echo" });
        let h = mare_host::Host::new(b.opts).await.unwrap();
        assert!(h.kernel.is_active("alpha"));
        let (before, runs, broken): (bool, i64, bool) =
            eval(&h, "return mare.g.init_before_apply, mare.g.config_runs, mare.g.broken_config == true").await;
        assert!(before, "init runs before the package's plugins load");
        assert_eq!(runs, 1);
        assert!(!broken, "config() of a package that failed to install doesn't run");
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
        assert!(h.kernel.is_active("beta") && !h.kernel.is_active("alpha"));
        let runs: i64 = eval(&h, "return mare.g.config_runs").await;
        assert_eq!(runs, 2, "packages' config() runs again after the reload");
        let lock = mare_pkg::read_lock().unwrap();
        assert!(lock.packages.contains_key("me/beta"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mare_init_keeps_a_luarc_the_user_changed() {
    local(async {
        let env = TestEnv::new().await;
        let luarc = env.config_dir().join(".luarc.json");
        let out = mare_plugin::runtime::init().unwrap().join("\n");
        assert!(out.contains("wrote") && luarc.exists(), "{out}");
        assert!(mare_plugin::runtime::init().unwrap().join("\n").contains("wrote"), "still mare's own: refreshed");
        std::fs::write(&luarc, "{ \"mine\": true }\n").unwrap();
        let out = mare_plugin::runtime::init().unwrap().join("\n");
        assert!(out.contains("kept") && out.contains(".luarc.json"), "{out}");
        assert_eq!(std::fs::read_to_string(&luarc).unwrap(), "{ \"mine\": true }\n");
    })
    .await
}
