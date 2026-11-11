//! Extras recommended by project markers, and the news after an upgrade.

use super::*;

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
