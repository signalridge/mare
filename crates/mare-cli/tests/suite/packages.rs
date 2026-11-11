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

/// The `request/ready` deny reason (startup or reload incomplete), or None when requests may run.
async fn blocked_reason(h: &mare_host::Host) -> Option<String> {
    global(h, "RC", mare_kernel::root_ctx(&h.kernel).unwrap());
    let (decision, reason): (String, Option<String>) =
        eval(h, "local v = RC:policy('request/ready', {}); return v.decision, v.reason").await;
    (decision == "deny").then(|| reason.unwrap_or_default())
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

/// A fake extras catalog (SPEC §3.3 part 3.5 tests): a git repository in a temporary directory,
/// reached through a `file://` address — git's `url.<file://…>.insteadOf` stands in for
/// signalridge/mare-plugins — and fetched the way `/pkg` does. Keep the returned directory alive.
fn catalog(env: &mut TestEnv) -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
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
    std::fs::write(root.join("plugins/docs/NEWS.md"), "## 1.1.0\n- docs got better\n").unwrap();
    std::fs::write(
        root.join("extras.toml"),
        "[renamed]\n\"lang.rusty\" = \"lang.rust\"\n[deprecated]\n\"tools.old\" = \"merged into tools.docs\"\n",
    )
    .unwrap();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "catalog"]);
    let url = format!("file://{}", root.display());
    env.set_var("GIT_CONFIG_COUNT", "1");
    env.set_var("GIT_CONFIG_KEY_0", format!("url.{url}.insteadOf"));
    env.set_var("GIT_CONFIG_VALUE_0", "https://github.com/signalridge/mare-plugins.git");
    let mut log = vec![];
    let r = mare_pkg::fetch_catalog(&mut |l| log.push(l));
    assert!(r.is_ok(), "{r:?} {log:?}");
    let checkout = env.home.path().join("data/packages/github.com/signalridge/mare-plugins");
    assert!(checkout.join(".git").exists() && checkout.join("plugins/rust/mare-pkg.toml").exists(), "{log:?}");
    repo
}

#[tokio::test]
async fn extras_are_recommended_by_project_markers_never_conflicting_and_renames_migrate() {
    local(async {
        let mut env = TestEnv::new().await;
        let _catalog = catalog(&mut env);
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
        let mut env = TestEnv::new().await;
        let _catalog = catalog(&mut env);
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
  {{ "me/broken", url = {:?}, enabled = false, config = function() mare.g.broken_config = true end }},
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

#[tokio::test]
async fn interactive_start_waits_for_first_frame_before_installing_required_package() {
    local(async {
        let env = TestEnv::new().await;
        let repo = package_repo("startup_probe", None, "v1.0.0");
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                "mare.setup {{ model = 'faux/echo' }}; mare.packages {{ {{ 'me/startup', url = {:?} }} }}",
                repo.path().to_string_lossy()
            ),
        )
        .unwrap();
        let opts = env.host().user_config(false).no_session().opts;
        let ui = mare_shared::ui::UiShared::new();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let startup = tokio::task::spawn_local(mare_host::Host::with_ui_first_frame(opts, ui, tx));
        let mare_host::InstallStart { shown, mut progress } =
            tokio::time::timeout(std::time::Duration::from_secs(5), rx).await.unwrap().unwrap();
        assert!(!startup.is_finished(), "host must wait for the input frame");
        assert!(mare_pkg::installed(&json!({ "packages": [{ "name": "me/startup", "url": repo.path() }] })).is_empty());
        shown.send(()).unwrap();
        let h = tokio::time::timeout(std::time::Duration::from_secs(30), startup).await.unwrap().unwrap().unwrap();
        // the activity area's progress lines (SPEC §3.3), closed once installation is over
        let mut lines = vec![];
        while let Some(l) = progress.recv().await {
            lines.push(l);
        }
        assert_eq!(
            lines,
            ["Installing packages (0/1): me/startup", "Installing packages (1/1): me/startup done"],
            "{lines:?}"
        );
        assert!(eval::<bool>(&h, "return mare.g.startup_probe == true").await);
        assert!(h.kernel.plugin_status().iter().any(|(name, _, active)| name == "permissions" && *active));
        assert!(h.prompt("hello", json!({})).await.unwrap()["error"].is_null());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn interactive_start_blocks_requests_for_a_missing_package() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        let missing = env.cwd.join("no-such-local-repo.git");
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                "mare.setup {{ model = 'faux/echo' }}; mare.packages {{ {{ 'me/missing', url = {:?} }} }}",
                missing.to_string_lossy()
            ),
        )
        .unwrap();
        let opts = env.host().user_config(false).no_session().opts;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let startup =
            tokio::task::spawn_local(mare_host::Host::with_ui_first_frame(opts, mare_shared::ui::UiShared::new(), tx));
        tokio::time::timeout(std::time::Duration::from_secs(5), rx).await.unwrap().unwrap().shown.send(()).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), startup).await.unwrap().unwrap();
        let h = result.expect("startup must not refuse a missing package");
        let reason = blocked_reason(&h).await.expect("the first request is blocked");
        assert!(reason.contains("required packages unavailable") && reason.contains("me/missing"), "{reason}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn interactive_frame_and_input_precede_slow_package_install() {
    use std::io::{Read, Write};
    use std::os::fd::{FromRawFd, RawFd};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    local(async {
        let env = TestEnv::new().await;
        let repo = package_repo("slow_start", None, "v1.0.0");
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), format!(
            "mare.setup {{ model = 'faux/echo', logo = false }}; mare.packages {{ {{ 'me/slow', url = {:?} }} }}",
            repo.path().to_string_lossy()
        )).unwrap();
        let real_git = Command::new("which").arg("git").output().unwrap();
        let real_git = String::from_utf8(real_git.stdout).unwrap().trim().to_string();
        let bin = env.home.path().join("test-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let wrapper = bin.join("git");
        std::fs::write(&wrapper, format!("#!/bin/sh\nprintf started > \"$MARE_TEST_GIT_STARTED\"\nwhile [ ! -f \"$MARE_TEST_GIT_RELEASE\" ]; do /bin/sleep 0.05; done\nexec {:?} \"$@\"\n", real_git)).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = env.home.path().join("git-started");
        let release = env.home.path().join("git-release");
        let mut master: RawFd = -1;
        let mut slave: RawFd = -1;
        let mut size = libc::winsize { ws_row: 30, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: openpty writes two descriptors and uses a valid winsize; the descriptors are
        // transferred to owned File values exactly once below.
        assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::addr_of_mut!(size)) }, 0);
        // SAFETY: openpty returned valid owned descriptors; dup creates distinct owned handles.
        let mut master = unsafe { std::fs::File::from_raw_fd(master) };
        let slave = unsafe { std::fs::File::from_raw_fd(slave) };
        let flags = unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&master), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&master), libc::F_SETFL, flags | libc::O_NONBLOCK) }, 0);
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let mut child = Command::new(mare_bin()).arg("--no-session")
            .env("MARE_HOME", env.home.path()).env("MARE_NO_TERM_PROBE", "1")
            .env("MARE_TEST_GIT_STARTED", &started).env("MARE_TEST_GIT_RELEASE", &release)
            .env("PATH", path).env("TERM", "xterm-256color")
            .current_dir(&env.cwd)
            .stdin(Stdio::from(slave.try_clone().unwrap())).stdout(Stdio::from(slave.try_clone().unwrap())).stderr(Stdio::from(slave))
            .spawn().unwrap();
        let mut parser = vt100::Parser::new(std::num::NonZeroU16::new(30).unwrap(), std::num::NonZeroU16::new(100).unwrap(), 2000);
        let mut bytes = [0u8; 8192];
        let start = Instant::now();
        // Enter during the install sends nothing and holds nothing (pi `handleStartupSubmit`): the
        // text stays in the input box; once startup is ready nothing goes on its own, and Enter
        // sends it
        let mut typed = false;
        let mut released = false;
        let mut ready_at: Option<Instant> = None;
        let mut last_enter = Instant::now();
        let mut answered = false;
        while start.elapsed() < Duration::from_secs(30) {
            match master.read(&mut bytes) {
                Ok(n) if n > 0 => parser.process(&bytes[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {},
                Ok(_) => {},
                Err(e) => panic!("reading startup pty: {e}"),
            }
            let screen = parser.screen().contents();
            if started.exists() && screen.contains("Installing packages (0/1): me/slow") && !typed {
                master.write_all(b"hello\r").unwrap();
                typed = true;
            }
            if typed && screen.contains("startup is still in progress") && screen.contains("hello") && !released {
                assert!(!screen.contains("echo: hello"), "request started before installation: {screen}");
                std::fs::write(&release, "go").unwrap();
                released = true;
            }
            if released && ready_at.is_none() && !screen.contains("Installing packages") {
                ready_at = Some(Instant::now());
            }
            if let Some(at) = ready_at {
                if at.elapsed() < Duration::from_millis(800) {
                    assert!(!screen.contains("echo: hello"), "sent on its own after the install: {screen}");
                } else if last_enter.elapsed() > Duration::from_millis(300) {
                    // Enter until startup (trust, session) is ready: a refused Enter keeps the text
                    master.write_all(b"\r").unwrap();
                    last_enter = Instant::now();
                }
            }
            if released && screen.contains("echo: hello") { answered = true; break; }
            if let Some(status) = child.try_wait().unwrap() { panic!("mare exited {status}; screen: {screen}"); }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let screen = parser.screen().contents();
        let _ = child.kill();
        let _ = child.wait();
        assert!(typed && released && answered, "typed={typed} released={released} answered={answered}; screen: {screen}");
    }).await
}

#[tokio::test]
async fn interactive_start_blocks_requests_for_a_failed_package_plugin() {
    local(async {
        let env = TestEnv::new().await;
        let repo = package_repo("broken_start", None, "v1.0.0");
        std::fs::write(
            repo.path().join("plugins/broken_start/init.lua"),
            "return { name = 'broken_start', apply = function() error('startup plugin sentinel') end }",
        )
        .unwrap();
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", "break plugin"]);
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                "mare.setup {{ model = 'faux/echo' }}; mare.packages {{ {{ 'me/broken', url = {:?}, branch = 'main' }} }}",
                repo.path().to_string_lossy()
            ),
        )
        .unwrap();
        let opts = env.host().user_config(false).no_session().opts;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let startup =
            tokio::task::spawn_local(mare_host::Host::with_ui_first_frame(opts, mare_shared::ui::UiShared::new(), tx));
        tokio::time::timeout(std::time::Duration::from_secs(5), rx).await.unwrap().unwrap().shown.send(()).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), startup).await.unwrap().unwrap();
        let h = result.expect("startup must not refuse a failed plugin");
        let reason = blocked_reason(&h).await.expect("the first request is blocked");
        assert!(reason.contains("broken_start") && reason.contains("failed to start"), "{reason}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn noninteractive_modes_block_requests_for_an_unavailable_package() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        let missing = env.cwd.join("missing-required-directory");
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                "mare.setup {{ model = 'faux/echo' }}; mare.packages {{ {{ dir = {:?}, name = 'local-missing' }} }}",
                missing.to_string_lossy()
            ),
        )
        .unwrap();
        for mode in [
            mare_shared::ui::Mode::Print,
            mare_shared::ui::Mode::Json,
            mare_shared::ui::Mode::Rpc,
            mare_shared::ui::Mode::Acp,
        ] {
            let mut opts = env.host().user_config(false).no_session().opts;
            opts.mode = mode;
            let h = mare_host::Host::new(opts).await.expect("startup must not refuse a missing package");
            let reason = blocked_reason(&h).await.unwrap_or_else(|| panic!("{mode:?} accepted a missing package"));
            assert!(reason.contains("local-missing"), "{mode:?}: {reason}");
            let prompt = h.prompt("hello", json!({})).await.unwrap();
            assert!(prompt.to_string().contains("local-missing"), "{mode:?}: {prompt}");
            h.shutdown().await;
        }
    })
    .await
}

/// Write `~/.config/mare/plugins/<name>/init.lua`.
fn user_plugin(env: &TestEnv, name: &str, code: &str) -> std::path::PathBuf {
    let plugin = env.config_dir().join("plugins").join(name).join("init.lua");
    std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
    std::fs::write(&plugin, code).unwrap();
    plugin
}

/// SPEC §3.3: an optional plugin that fails to start doesn't block requests and doesn't stop
/// the plugins around it (lazy.nvim `Util.try`) — it is one short warning (notice, `/status`,
/// the status line, headless stderr; the traceback in the problems) until a full /reload.
#[tokio::test]
async fn a_failed_optional_user_plugin_warns_and_requests_continue() {
    local(async {
        let env = TestEnv::new().await;
        user_plugin(&env, "a_fine", "return { name = 'a_fine', apply = function() mare.g.a_fine = true end }");
        let plugin = user_plugin(
            &env,
            "broken_user",
            "return { name = 'broken_user', apply = function() error('user plugin sentinel') end }",
        );
        user_plugin(&env, "z_fine", "return { name = 'z_fine', apply = function() mare.g.z_fine = true end }");
        std::fs::write(env.config_dir().join("init.lua"), "mare.setup { model = 'faux/echo' }").unwrap();
        let opts = env.host().user_config(false).no_session().opts;
        let h = mare_host::Host::new(opts).await.expect("startup must not refuse a failed plugin");
        assert_eq!(blocked_reason(&h).await, None, "an optional plugin doesn't block");
        let warnings = h.plugin_warnings();
        assert!(
            warnings.len() == 1 && warnings[0].contains("broken_user") && warnings[0].contains("user plugin sentinel"),
            "{warnings:?}"
        );
        assert!(warnings[0].starts_with("plugin `broken_user` setup failed ("), "{warnings:?}");
        assert!(warnings[0].contains("/reload") && warnings[0].contains("mare --clean"), "{warnings:?}");
        assert!(!warnings[0].contains("stack traceback"), "the traceback isn't in the notice: {warnings:?}");
        assert_eq!(h.startup_notices(), vec![(warnings[0].clone(), "warning")], "shown once");
        let problems = h.kernel.problems().join("\n");
        assert!(problems.contains("user plugin sentinel") && problems.contains("stack traceback"), "{problems}");
        assert!(eval::<bool>(&h, "return mare.g.a_fine and mare.g.z_fine").await, "the others load");
        let prompt = h.prompt("hello", json!({})).await.unwrap();
        assert!(prompt["error"].is_null(), "{prompt}");
        let failed: (String, bool) = eval(&h, "local f = mare._plugin_failures()[1]; return f.plugin, f.blocks").await;
        assert_eq!(failed, ("broken_user".to_string(), false));
        std::fs::write(&plugin, "return { name = 'broken_user', apply = function() end }").unwrap();
        let out = h.reload_all().await.unwrap();
        assert_eq!(out["notices"], json!([]), "{out}");
        assert!(h.plugin_warnings().is_empty(), "a full reload clears the warning");
        assert_eq!(eval::<usize>(&h, "return #mare._plugin_failures()").await, 0);
        assert!(!h.kernel.problems().join("\n").contains("sentinel"), "{:?}", h.kernel.problems());
        h.shutdown().await;
    })
    .await
}

/// SPEC §3.6: an init.lua that fails doesn't stop the interactive startup (WezTerm, Neovim, pi),
/// so slash commands and /reload work — but every model request is refused until it is fixed and
/// a reload succeeds (Codex's caution: the half-read config may lack the user's limits).
#[tokio::test]
async fn a_failing_init_lua_starts_but_blocks_requests_until_reload() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        let init = env.config_dir().join("init.lua");
        for (code, line) in [
            ("mare.setup { model = 'faux/echo' }\nlocal x = nil\nx.y = 1\n", Some("init.lua:3")),
            ("mare.setup { model = 'faux/echo'\n", None),
        ] {
            std::fs::write(&init, code).unwrap();
            let mut opts = env.host().user_config(false).no_session().opts;
            opts.config = json!({ "model": "faux/echo" });
            let h = mare_host::Host::new(opts).await.expect("a broken init.lua must not stop startup");
            let reason = blocked_reason(&h).await.expect("every request is blocked");
            assert!(
                reason.starts_with("init.lua has an error (")
                    && reason.contains("/reload")
                    && reason.contains("mare --clean"),
                "{reason}"
            );
            if let Some(line) = line {
                assert!(reason.contains(line) && reason.contains("attempt to index"), "{reason}");
            }
            assert!(h.plugin_warnings().is_empty(), "{:?}", h.plugin_warnings());
            assert_eq!(h.startup_notices(), vec![(reason.clone(), "error")], "shown once");
            assert!(h.config_error().is_some_and(|e| e.starts_with("init.lua has an error")));
            let prompt = h.prompt("hello", json!({})).await.unwrap();
            assert_eq!(prompt["not_sent"], true, "{prompt}");
            assert!(prompt["error"].as_str().unwrap().starts_with("init.lua has an error"), "{prompt}");
            assert!(h.kernel.problems().iter().any(|p| p.starts_with("Error detected while processing")));
            std::fs::write(&init, "mare.setup { model = 'faux/echo' }\n").unwrap();
            h.reload_all().await.unwrap();
            assert_eq!(blocked_reason(&h).await, None, "a successful reload lifts the block");
            assert!(h.config_error().is_none());
            h.shutdown().await;
        }
    })
    .await
}

/// SPEC §3.6: /reload follows the startup rule — a plugin it can't bring back blocks requests
/// only when it is essential, required or from a package; any other is a warning.
#[tokio::test]
async fn a_plugin_failing_on_reload_blocks_only_when_essential() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), "mare.setup { model = 'faux/echo' }").unwrap();
        // fails once `mare.g.break_<name>` is set — the new and the previous definition alike
        let flaky = |name: &str, required: bool| {
            format!("return {{ name = '{name}', required = {required}, apply = function() if mare.g.break_{name} then error('reload sentinel') end end }}")
        };
        user_plugin(&env, "optional_one", &flaky("optional_one", false));
        user_plugin(&env, "must_have", &flaky("must_have", true));
        let opts = env.host().user_config(false).no_session().opts;
        let h = mare_host::Host::new(opts).await.unwrap();
        assert_eq!(blocked_reason(&h).await, None);
        exec(&h, "mare.g.break_optional_one = true").await;
        let out = h.reload_all().await.unwrap();
        assert!(!h.kernel.is_active("optional_one"));
        assert!(out["notices"].to_string().contains("plugin `optional_one` setup failed"), "{out}");
        assert_eq!(blocked_reason(&h).await, None, "a non-essential plugin only warns");
        assert!(h.prompt("hello", json!({})).await.unwrap()["error"].is_null());
        assert!(h.plugin_warnings().iter().any(|w| w.contains("optional_one")), "{:?}", h.plugin_warnings());
        exec(&h, "mare.g.break_must_have = true").await;
        h.reload_all().await.unwrap();
        let reason = blocked_reason(&h).await.expect("a required plugin blocks");
        assert!(reason.starts_with("plugins are not ready:") && reason.contains("must_have"), "{reason}");
        assert!(!reason.contains("optional_one"), "{reason}");
        exec(&h, "mare.g.break_must_have = nil; mare.g.break_optional_one = nil").await;
        h.reload_all().await.unwrap();
        assert_eq!(blocked_reason(&h).await, None);
        assert!(h.plugin_warnings().is_empty(), "{:?}", h.plugin_warnings());
        h.shutdown().await;
    })
    .await
}

/// A plugin declaring `required = true`, and an essential one (here a replacement of the
/// built-in `permissions`), block every request when they fail, until a full /reload succeeds.
#[tokio::test]
async fn required_and_essential_plugin_failures_block_requests_until_reload() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), "mare.setup { model = 'faux/echo' }").unwrap();
        for (name, code) in [
            ("must_have", "return { name = 'must_have', required = true, apply = function() error('required sentinel') end }"),
            (
                "permissions",
                "return { name = 'permissions', override = true, provide = { 'permissions' }, apply = function() error('policy sentinel') end }",
            ),
        ] {
            let plugin = user_plugin(&env, name, code);
            let opts = env.host().user_config(false).no_session().opts;
            let h = mare_host::Host::new(opts).await.expect("startup must not refuse a failed plugin");
            let reason = blocked_reason(&h).await.unwrap_or_else(|| panic!("{name} must block"));
            assert!(reason.contains(name) && reason.contains("failed to start"), "{reason}");
            assert!(h.plugin_warnings().is_empty(), "a blocking failure is not a mere warning");
            let prompt = h.prompt("hello", json!({})).await.unwrap();
            assert!(prompt.to_string().contains("startup is incomplete"), "{prompt}");
            assert_eq!(prompt["not_sent"], true, "nothing went to the model: {prompt}");
            assert_eq!(h.startup_notices().len(), 1, "one notice: {:?}", h.startup_notices());
            std::fs::remove_dir_all(plugin.parent().unwrap()).unwrap();
            h.reload_all().await.unwrap();
            assert_eq!(blocked_reason(&h).await, None, "{name}: a full reload lifts the block");
            h.shutdown().await;
        }
    })
    .await
}

/// A failed provider plugin blocks only requests with the selected model of that provider:
/// another model works; switching to one of its models blocks with the reason.
#[tokio::test]
async fn a_failed_provider_plugin_blocks_only_its_selected_models() {
    local(async {
        let env = TestEnv::new().await;
        user_plugin(
            &env,
            "provider-other",
            "return { name = 'provider-other', inject = { 'llm' }, apply = function() error('provider sentinel') end }",
        );
        std::fs::write(env.config_dir().join("init.lua"), "mare.setup { model = 'faux/echo' }").unwrap();
        let opts = env.host().user_config(false).no_session().opts;
        let h = mare_host::Host::new(opts).await.expect("startup must not refuse a failed plugin");
        assert_eq!(blocked_reason(&h).await, None, "the selected model's provider works");
        assert!(h.plugin_warnings().iter().any(|w| w.contains("provider-other")), "{:?}", h.plugin_warnings());
        assert!(h.prompt("hello", json!({})).await.unwrap()["error"].is_null());
        global(&h, "L", h.service_table("llm").unwrap());
        let selected: String = eval(&h, "return L:set_model(nil, 'other/big', { save = false }).ref").await;
        assert_eq!(selected, "other/big", "the model stays selectable, never a silent fallback");
        let reason = blocked_reason(&h).await.expect("its provider failed");
        assert!(
            reason.contains("other/big") && reason.contains("provider-other") && reason.contains("provider sentinel"),
            "{reason}"
        );
        let prompt = h.prompt("hello", json!({})).await.unwrap();
        assert!(prompt.to_string().contains("provider other is unavailable"), "{prompt}");
        exec(&h, "L:set_model(nil, 'faux/echo', { save = false })").await;
        assert_eq!(blocked_reason(&h).await, None, "back on a working provider");
        h.shutdown().await;
    })
    .await
}

/// provider-openai-compat registers several providers: when it fails, only the names it declares
/// (its built-in endpoints, its configured endpoints, `providers.<name>` over Chat Completions)
/// are blamed on it — another failed provider plugin is not, and a misspelled provider is an
/// unknown model, not an unavailable one.
#[tokio::test]
async fn a_failed_multi_provider_plugin_is_blamed_only_for_the_providers_it_declares() {
    local(async {
        let env = TestEnv::new().await;
        user_plugin(
            &env,
            "provider-openai-compat",
            "return { name = 'provider-openai-compat', override = true, inject = { 'llm' }, apply = function() error('compat sentinel') end }",
        );
        user_plugin(
            &env,
            "provider-other",
            "return { name = 'provider-other', inject = { 'llm' }, apply = function() error('other sentinel') end }",
        );
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.setup { model = 'faux/echo',\n\
               providers = { acct2 = { base_url = 'http://localhost:1/v1' } } }\n\
             mare.plugin('provider-openai-compat', { endpoints = { myserver = { base_url = 'http://localhost:2/v1', models = {} } } })",
        )
        .unwrap();
        let opts = env.host().user_config(false).no_session().opts;
        let h = mare_host::Host::new(opts).await.expect("startup must not refuse a failed plugin");
        global(&h, "L", h.service_table("llm").unwrap());
        for declared in ["deepseek/x", "myserver/x", "acct2/x"] {
            exec(&h, &format!("L:set_model(nil, '{declared}', {{ save = false }})")).await;
            let reason = blocked_reason(&h).await.unwrap_or_else(|| panic!("{declared} must be unavailable"));
            assert!(reason.contains("compat sentinel"), "{declared}: {reason}");
            assert!(!reason.contains("other sentinel"), "{declared}: provider-other is not blamed: {reason}");
        }
        // its own plugin is still exact
        exec(&h, "L:set_model(nil, 'other/x', { save = false })").await;
        let reason = blocked_reason(&h).await.expect("provider-other failed");
        assert!(reason.contains("other sentinel") && !reason.contains("compat sentinel"), "{reason}");
        // a misspelled provider is unknown, whoever failed
        let err: String = eval(&h, "local ok, e = pcall(L.set_model, L, nil, 'deepseeek/x', { save = false }); return tostring(e)").await;
        assert!(err.contains("unknown model: deepseeek/x"), "{err}");
        h.shutdown().await;
    })
    .await
}

/// The built-in endpoint names `llm.provider_failure` knows are the ones the plugin ships.
#[tokio::test]
async fn provider_failure_knows_the_endpoints_openai_compat_ships() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).no_session().build().await;
        global(&h, "SRC", mare_plugin::loader::builtin_text("provider-openai-compat").unwrap().into_owned());
        let (shipped, known): (Vec<String>, Vec<String>) = eval(
            &h,
            r#"
            local def = load(SRC)()
            local names = {}
            for n in pairs(def.config.endpoints) do names[#names + 1] = n end
            table.sort(names)
            local known = { table.unpack(require("llm.provider_failure").COMPAT_BUILTIN) }
            table.sort(known)
            return names, known
            "#,
        )
        .await;
        assert_eq!(shipped, known);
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
               for _, s in ipairs(X:skills(nil)) do
                 if s.name == "pkg-skill" then skill = true end
                 if s.name == "shadowed" then shadowed = s.description end
               end
               local prompt = false
               for _, t in ipairs(X:templates(nil)) do prompt = prompt or t.name == "pkgprompt" end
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
               for _, s in ipairs(X:skills(nil)) do skill = skill or s.name == "pkg-skill" end
               for _, t in ipairs(X:templates(nil)) do prompt = prompt or t.name == "pkgprompt" end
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
    mare_host::Host::new(b.opts).await.unwrap()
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
            "return { name = 'review', override = true, apply = function() mare.g.review = true end }",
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

/// The readiness contract (SPEC §3.6 part six) runs in one order whatever the load order: the
/// host, then llm (model, credentials), then listeners without a priority — also after the llm
/// plugin is reloaded (its listeners are registered again, after the user's). A prompt the model
/// can't take is "not sent", before anything goes to a provider.
#[tokio::test]
async fn readiness_refuses_in_one_order_and_before_anything_is_sent() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "answered" }])).no_session().build().await;
        expose(&h);
        exec(&h, "C:on('request/ready', function() if mare.g.veto then return { decision = 'deny', reason = 'user veto' } end end)").await;
        let pick = "L:set_model(nil, 'anthropic/claude-sonnet-5-5', { save = false }); mare.g.veto = true";
        let missing = "model anthropic/claude-sonnet-5-5: Anthropic is not configured: run `mare login anthropic`";
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, pick).await;
        let reason = blocked_reason(&h).await.unwrap();
        assert!(reason.starts_with(missing), "llm's band runs before a listener without a priority: {reason}");
        let prompt = h.prompt("hello", json!({})).await.unwrap();
        assert_eq!(prompt["not_sent"], true, "{prompt}");
        assert!(prompt["error"].as_str().unwrap().starts_with(missing), "{prompt}");
        h.kernel.reload(Some("llm")).await.unwrap();
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, pick).await;
        let reason = blocked_reason(&h).await.unwrap();
        assert!(reason.starts_with(missing), "the same order after a reload: {reason}");
        exec(&h, "L:set_model(nil, 'faux/echo', { save = false })").await;
        assert_eq!(blocked_reason(&h).await.as_deref(), Some("user veto"));
        exec(&h, "mare.g.veto = nil").await;
        let prompt = h.prompt("hello", json!({})).await.unwrap();
        assert!(prompt["error"].is_null(), "{prompt}");
        h.shutdown().await;
    })
    .await
}

/// The host's vote comes first: with a config error and a model without credentials, the reason
/// is the config error; once it is fixed, the model's.
#[tokio::test]
async fn readiness_reports_the_host_before_the_model() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        let init = env.config_dir().join("init.lua");
        std::fs::write(&init, "mare.setup { model = 'anthropic/claude-sonnet-5-5' }\nerror('init sentinel')\n")
            .unwrap();
        let opts = env.host().user_config(false).no_session().opts;
        let h = mare_host::Host::new(opts).await.unwrap();
        let reason = blocked_reason(&h).await.unwrap();
        assert!(reason.starts_with("init.lua has an error") && reason.contains("init sentinel"), "{reason}");
        std::fs::write(&init, "mare.setup { model = 'anthropic/claude-sonnet-5-5' }\n").unwrap();
        h.reload_all().await.unwrap();
        let reason = blocked_reason(&h).await.unwrap();
        assert!(reason.contains("Anthropic is not configured"), "then the model: {reason}");
        h.shutdown().await;
    })
    .await
}

/// A replacement `llm` service owns its readiness: the built-in llm doesn't judge while it isn't
/// the active service (it would refuse with its own model, providers and credentials).
#[tokio::test]
async fn a_replaced_llm_service_is_judged_by_the_replacement_only() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, "L:set_model(nil, 'anthropic/claude-sonnet-5-5', { save = false })").await;
        assert!(blocked_reason(&h).await.is_some_and(|r| r.contains("Anthropic is not configured")));
        let replaced: bool = eval(
            &h,
            "local base = C:service('llm')
             C:provide('llm', setmetatable({}, { __index = base }))
             return C:service('llm') ~= base",
        )
        .await;
        assert!(replaced);
        assert_eq!(blocked_reason(&h).await, None, "the built-in llm steps aside");
        h.shutdown().await;
    })
    .await
}

/// A system prompt that can't be built (a section raising) is "not sent" with the reason, not a
/// failed turn after the prompt was taken; once it builds, the prompt goes out.
#[tokio::test]
async fn a_system_prompt_that_cannot_be_built_is_not_sent() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "answered" }])).no_session().build().await;
        expose(&h);
        exec(
            &h,
            "C:inject('context'):section({ name = 'boom', text = function() if mare.g.boom then error('section sentinel') end end })
             mare.g.boom = true",
        )
        .await;
        let prompt = h.prompt("hello", json!({})).await.unwrap();
        assert_eq!(prompt["not_sent"], true, "{prompt}");
        let error = prompt["error"].as_str().unwrap();
        assert!(error.starts_with("system prompt could not be built:") && error.contains("section sentinel"), "{error}");
        exec(&h, "mare.g.boom = nil").await;
        let prompt = h.prompt("hello", json!({})).await.unwrap();
        assert!(prompt["error"].is_null(), "{prompt}");
        h.shutdown().await;
    })
    .await
}
