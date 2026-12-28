//! `MARE_OFFLINE` keeps fetching the extras catalog off the network: a cached catalog stays
//! listed as it is and a missing one is not cloned.

use std::path::Path;
use std::process::Command;

/// MARE_HOME, MARE_OFFLINE and the git environment are process-wide: tests in this binary take turns.
static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn have_git() -> bool {
    Command::new("git").arg("--version").output().is_ok()
}

fn git(dir: &Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    let ok = cmd
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "git {args:?}");
}

fn commit_catalog(root: &Path, version: &str) {
    let dir = root.join("plugins").join("catalogued");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mare-plugin.toml"), format!("name = \"catalogued\"\nversion = {version:?}\n")).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", version]);
}

/// A fresh MARE_HOME and a local catalog repository standing in for signalridge/mare-plugins.
struct Env {
    _home: tempfile::TempDir,
    src: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        git(src.path(), &["init", "-q", "-b", "main"]);
        commit_catalog(src.path(), "1.0.0");
        let mirror = format!("url.file://{}.insteadOf", src.path().display());
        unsafe {
            std::env::set_var("MARE_HOME", home.path());
            std::env::remove_var("MARE_OFFLINE");
            std::env::set_var("GIT_CONFIG_COUNT", "1");
            std::env::set_var("GIT_CONFIG_KEY_0", &mirror);
            std::env::set_var("GIT_CONFIG_VALUE_0", "https://github.com/signalridge/mare-plugins.git");
        }
        Self { _home: home, src }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        unsafe {
            std::env::remove_var("MARE_OFFLINE");
            std::env::remove_var("GIT_CONFIG_COUNT");
            std::env::remove_var("GIT_CONFIG_KEY_0");
            std::env::remove_var("GIT_CONFIG_VALUE_0");
        }
    }
}

fn catalog_dir() -> std::path::PathBuf {
    let root = mare_shared::paths::packages_dir();
    let checkout = mare_plugin_manager::checkout_dir(&mare_plugin_manager::source::expand(
        "signalridge/mare-plugins",
        mare_plugin_manager::DEFAULT_URL_FORMAT,
    ));
    root.join(".catalogs").join(checkout.strip_prefix(&root).unwrap())
}

#[test]
fn offline_does_not_clone_a_missing_catalog() {
    if !have_git() {
        return;
    }
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _env = Env::new();
    unsafe { std::env::set_var("MARE_OFFLINE", "1") };
    let cfg = serde_json::json!({});

    let err = mare_plugin_manager::fetch_catalog_for(&cfg, &mut |_| ()).unwrap_err();
    assert!(format!("{err:#}").contains("MARE_OFFLINE"), "{err:#}");
    assert!(!catalog_dir().join(".git").exists(), "offline fetch must not clone the catalog");
    assert!(mare_plugin_manager::catalog_for(&cfg).unwrap().is_empty());
}

#[test]
fn offline_keeps_a_cached_catalog_listed_without_fetching() {
    if !have_git() {
        return;
    }
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env = Env::new();
    let cfg = serde_json::json!({});
    mare_plugin_manager::fetch_catalog_for(&cfg, &mut |_| ()).unwrap();
    commit_catalog(env.src.path(), "2.0.0");

    unsafe { std::env::set_var("MARE_OFFLINE", "1") };
    mare_plugin_manager::fetch_catalog_for(&cfg, &mut |_| ()).unwrap();
    let catalog = mare_plugin_manager::catalog_for(&cfg).unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].manifest.version.as_deref(), Some("1.0.0"), "offline fetch must not move the catalog");
}
