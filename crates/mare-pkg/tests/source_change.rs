//! Changing a package's source URL must move the checkout to the new repository (and the lock
//! must describe what is actually checked out).

use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git").current_dir(dir).args(args).output().unwrap().status.success();
    assert!(ok, "git {args:?}");
}

fn repo(dir: &Path, file: &str) {
    std::fs::create_dir_all(dir.join("plugins")).unwrap();
    std::fs::write(dir.join("plugins").join(file), "return { name = 'x' }\n").unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["-c", "user.name=t", "-c", "user.email=t@t", "add", "."]);
    git(dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "init"]);
}

/// MARE_HOME is process-wide: tests in this binary take turns.
static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn commit(dir: &Path, file: &str) -> String {
    std::fs::write(dir.join("plugins").join(file), "return {}\n").unwrap();
    git(dir, &["-c", "user.name=t", "-c", "user.email=t@t", "add", "."]);
    git(dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", file]);
    let out = Command::new("git").current_dir(dir).args(["rev-parse", "HEAD"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn source_change_moves_checkout() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let _g = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    repo(a.path(), "from_a.lua");
    repo(b.path(), "from_b.lua");
    let cfg = |url: &Path| serde_json::json!({ "packages": [{ "name": "me/pkg", "url": url.to_string_lossy() }] });

    mare_pkg::sync(&cfg(a.path()), &mut |_| ()).unwrap();
    let pkg_a = mare_pkg::installed(&cfg(a.path())).remove(0);
    assert!(pkg_a.dir.join("plugins/from_a.lua").exists());

    // the config now points at B: upgrade must check out B (its own <host>/<path> checkout) and lock B
    mare_pkg::upgrade(&cfg(b.path()), None, &mut |_| ()).unwrap();
    let pkg = mare_pkg::installed(&cfg(b.path())).remove(0);
    assert_ne!(pkg.dir, pkg_a.dir, "checkouts are named by source");
    assert!(pkg.dir.join("plugins/from_b.lua").exists(), "still running the old repository's code");
    assert!(!pkg.dir.join("plugins/from_a.lua").exists());
    let lock = mare_pkg::read_lock().unwrap();
    let e = &lock.packages["me/pkg"];
    assert_eq!(e.url, b.path().to_string_lossy());
    let head = Command::new("git").current_dir(&pkg.dir).args(["rev-parse", "HEAD"]).output().unwrap();
    assert_eq!(e.commit, String::from_utf8_lossy(&head.stdout).trim());

    // and sync after a source change (no upgrade) also follows the new source
    mare_pkg::sync(&cfg(a.path()), &mut |_| ()).unwrap();
    assert!(mare_pkg::installed(&cfg(a.path())).remove(0).dir.join("plugins/from_a.lua").exists());
    assert_eq!(mare_pkg::read_lock().unwrap().packages["me/pkg"].url, a.path().to_string_lossy());
}

#[test]
fn sync_keeps_the_locked_commit_and_only_upgrade_advances_except_exact_pins() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let _g = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let src = tempfile::tempdir().unwrap();
    repo(src.path(), "v1.lua");
    let url = src.path().to_string_lossy().to_string();
    let cfg = |rev: Option<&str>| serde_json::json!({ "packages": [{ "name": "me/p", "url": url, "rev": rev }] });
    mare_pkg::sync(&cfg(None), &mut |_| ()).unwrap();
    let first = mare_pkg::read_lock().unwrap().packages["me/p"].commit.clone();
    let second = commit(src.path(), "v2.lua");
    // sync restores the lock; it never advances
    mare_pkg::sync(&cfg(None), &mut |_| ()).unwrap();
    assert_eq!(mare_pkg::read_lock().unwrap().packages["me/p"].commit, first);
    // upgrade advances
    mare_pkg::upgrade(&cfg(None), None, &mut |_| ()).unwrap();
    assert_eq!(mare_pkg::read_lock().unwrap().packages["me/p"].commit, second);
    // rev = "=<commit>": sync checks it out (init.lua's rev wins, noted); upgrade skips it
    let pin = format!("={first}");
    mare_pkg::sync(&cfg(Some(&pin)), &mut |_| ()).unwrap();
    assert_eq!(mare_pkg::read_lock().unwrap().packages["me/p"].commit, first);
    commit(src.path(), "v3.lua");
    mare_pkg::upgrade(&cfg(Some(&pin)), None, &mut |_| ()).unwrap();
    assert_eq!(mare_pkg::read_lock().unwrap().packages["me/p"].commit, first, "exact pins never move");
}

#[test]
fn a_corrupt_lock_stops_every_command_and_is_left_untouched() {
    let _g = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let lock = mare_shared::paths::lock_file();
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::write(&lock, "{ not json").unwrap();
    let cfg = serde_json::json!({ "packages": [] });
    for (what, r) in [
        ("sync", mare_pkg::sync(&cfg, &mut |_| ())),
        ("upgrade", mare_pkg::upgrade(&cfg, None, &mut |_| ())),
        ("list", mare_pkg::list(&cfg, &mut |_| ())),
        ("clean", mare_pkg::remove_unused(&cfg, &mut |_| ())),
    ] {
        let e = r.expect_err(what).to_string();
        assert!(e.contains("corrupt"), "{what}: {e}");
    }
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), "{ not json", "never treated as empty or rewritten");
}

#[test]
fn local_changes_are_flagged_not_refused_and_restore_returns_to_the_lock() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let _g = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let src = tempfile::tempdir().unwrap();
    repo(src.path(), "a.lua");
    let cfg = serde_json::json!({ "packages": [{ "name": "me/h", "url": src.path().to_string_lossy() }] });
    mare_pkg::sync(&cfg, &mut |_| ()).unwrap();
    let locked = mare_pkg::read_lock().unwrap().packages["me/h"].commit.clone();
    let dir = mare_pkg::installed(&cfg).remove(0).dir;
    // a locally edited checkout still syncs and loads (flagged only)
    std::fs::write(dir.join("plugins/a.lua"), "return { mine = true }\n").unwrap();
    mare_pkg::sync(&cfg, &mut |_| ()).expect("local changes are not refused");
    assert_eq!(std::fs::read_to_string(dir.join("plugins/a.lua")).unwrap(), "return { mine = true }\n");
    // restore leaves an edited checkout alone…
    mare_pkg::restore(&cfg, &mut |_| ()).unwrap();
    assert_eq!(std::fs::read_to_string(dir.join("plugins/a.lua")).unwrap(), "return { mine = true }\n");
    git(&dir, &["checkout", "--", "."]);
    // …and otherwise moves a checkout back to the locked commit, without touching the lock
    let newer = commit(src.path(), "b.lua");
    git(&dir, &["fetch", "-q", "origin"]);
    git(&dir, &["checkout", "-q", "--detach", &newer]);
    let lock_before = std::fs::read_to_string(mare_shared::paths::lock_file()).unwrap();
    mare_pkg::restore(&cfg, &mut |_| ()).unwrap();
    let head = Command::new("git").current_dir(&dir).args(["rev-parse", "HEAD"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), locked);
    assert_eq!(std::fs::read_to_string(mare_shared::paths::lock_file()).unwrap(), lock_before);
}

fn have_git() -> bool {
    Command::new("git").arg("--version").output().is_ok()
}

fn fresh_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    home
}

#[test]
fn each_package_succeeds_on_its_own_and_is_locked_as_soon_as_it_is_done() {
    if !have_git() {
        return;
    }
    let _g = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = fresh_home();
    let good = tempfile::tempdir().unwrap();
    repo(good.path(), "g.lua");
    let gone = good.path().join("no-such-repo");
    let cfg = serde_json::json!({ "pkg": { "concurrency": 4 }, "packages": [
        { "name": "me/bad", "url": gone.to_string_lossy() },
        { "name": "me/good", "url": good.path().to_string_lossy() },
    ]});
    let mut log = vec![];
    let e = mare_pkg::sync(&cfg, &mut |l| log.push(l)).unwrap_err().to_string();
    assert!(e.contains("1 package(s) failed") && e.contains("me/bad"), "{e}");
    // the good one is installed and locked although the bad one (declared first) failed
    let lock = mare_pkg::read_lock().unwrap();
    assert!(!lock.packages.contains_key("me/bad"));
    let entry = &lock.packages["me/good"];
    assert_eq!(entry.branch.as_deref(), Some("main"), "the lock records the branch");
    assert!(log.iter().any(|l| l == "● me/good") && log.iter().any(|l| l == "● me/bad"), "{log:?}");
    // a safe clone leaves no temporary directory behind
    let parent = mare_pkg::checkout_dir(&good.path().to_string_lossy()).parent().unwrap().to_path_buf();
    let leftovers: Vec<_> = std::fs::read_dir(&parent)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".cloning-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    // upgrade: per package too, and it lists the new commits (update log)
    commit(good.path(), "two.lua");
    let mut log = vec![];
    let _ = mare_pkg::upgrade(&cfg, None, &mut |l| log.push(l));
    assert!(log.iter().any(|l| l.contains("two.lua")), "new commits listed: {log:?}");
    assert_ne!(mare_pkg::read_lock().unwrap().packages["me/good"].commit, entry.commit);
}

#[test]
fn disabled_packages_keep_their_lock_entry_and_clean_drops_stale_ones_but_never_local_work() {
    if !have_git() {
        return;
    }
    let _g = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = fresh_home();
    let src = tempfile::tempdir().unwrap();
    repo(src.path(), "a.lua");
    let url = src.path().to_string_lossy().to_string();
    let decl = |enabled: bool| serde_json::json!({ "packages": [{ "name": "me/p", "url": url, "enabled": enabled }] });
    mare_pkg::sync(&decl(true), &mut |_| ()).unwrap();
    let locked = mare_pkg::read_lock().unwrap().packages["me/p"].clone();
    // disabled on this machine: sync keeps the entry (dotfiles don't flip back and forth)
    mare_pkg::sync(&decl(false), &mut |_| ()).unwrap();
    assert_eq!(mare_pkg::read_lock().unwrap().packages.get("me/p"), Some(&locked));
    let rows = mare_pkg::status(&decl(false)).unwrap();
    assert!(rows.iter().any(|r| r.name == "me/p" && r.disabled), "disabled packages are listed");
    // HEAD is shown, not the lock's commit
    let dir = mare_pkg::checkout_dir(&url);
    let newer = commit(src.path(), "b.lua");
    git(&dir, &["fetch", "-q", "origin"]);
    git(&dir, &["checkout", "-q", "--detach", &newer]);
    let row = mare_pkg::status(&decl(true)).unwrap().into_iter().find(|r| r.name == "me/p").unwrap();
    assert_eq!(row.commit.as_deref(), Some(newer.as_str()));
    assert_eq!(row.locked.as_deref(), Some(locked.commit.as_str()));
    // clean: a disabled package's checkout goes, its lock entry stays
    mare_pkg::remove_unused(&decl(false), &mut |_| ()).unwrap();
    assert!(!dir.exists());
    assert!(mare_pkg::read_lock().unwrap().packages.contains_key("me/p"));
    // undeclared: its stale lock entry is dropped; a checkout with local work is kept
    mare_pkg::sync(&decl(true), &mut |_| ()).unwrap();
    std::fs::write(dir.join("mine.txt"), "untracked work").unwrap();
    let none = serde_json::json!({ "packages": [] });
    let mut log = vec![];
    mare_pkg::remove_unused(&none, &mut |l| log.push(l)).unwrap();
    assert!(dir.join("mine.txt").exists(), "{log:?}");
    assert!(log.iter().any(|l| l.contains("local changes")), "{log:?}");
    assert!(!mare_pkg::read_lock().unwrap().packages.contains_key("me/p"));
    // the extras catalog checkout is never cleaned (the panel lists it)
    let catalog = mare_pkg::checkout_dir("https://github.com/signalridge/mare-plugins.git");
    std::fs::create_dir_all(&catalog).unwrap();
    git(&catalog, &["init", "-q"]);
    mare_pkg::remove_unused(&none, &mut |_| ()).unwrap();
    assert!(catalog.exists());
}

#[test]
fn a_corrupt_extras_file_is_reported_at_startup() {
    let _g = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = fresh_home();
    let p = mare_pkg::extras_path();
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, "{ broken").unwrap();
    let problems = mare_pkg::problems(&serde_json::json!({})).join("\n");
    assert!(problems.contains("extras not loaded") && problems.contains("extras.json"), "{problems}");
    // a newer format is refused, not rewritten
    std::fs::write(&p, r#"{"version":99,"extras":[]}"#).unwrap();
    assert!(mare_pkg::read_extras().unwrap_err().to_string().contains("newer mare"));
    assert!(mare_pkg::set_extra("lang.x", false).is_err());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), r#"{"version":99,"extras":[]}"#);
}

fn head_of(dir: &Path) -> String {
    let out = Command::new("git").current_dir(dir).args(["rev-parse", "HEAD"]).output().unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn upgrade_rolls_back_on_broken_submodule() {
    if !have_git() {
        return;
    }
    let _g = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = fresh_home();

    let src = tempfile::tempdir().unwrap();
    repo(src.path(), "v1.lua");
    let v1 = head_of(src.path());
    let url = src.path().to_string_lossy().to_string();
    let cfg = serde_json::json!({ "packages": [{ "name": "me/sub", "url": url, "branch": "main" }] });

    mare_pkg::sync(&cfg, &mut |_| ()).unwrap();
    let dir = mare_pkg::checkout_dir(&url);
    assert!(dir.join("plugins/v1.lua").exists());

    // v2 adds a new plugin file and a submodule pointing to a non-existent repo.
    std::fs::write(src.path().join("plugins/v2.lua"), "return {}\n").unwrap();
    std::fs::write(
        src.path().join(".gitmodules"),
        "[submodule \"missing\"]\n\tpath = missing\n\turl = /no/such/submodule/repo\n",
    )
    .unwrap();
    git(src.path(), &["-c", "user.name=t", "-c", "user.email=t@t", "add", "."]);
    git(
        src.path(),
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{v1},missing"),
        ],
    );
    git(src.path(), &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "v2 broken submodule"]);

    let mut log = vec![];
    assert!(mare_pkg::upgrade(&cfg, None, &mut |l| log.push(l)).is_err());
    assert!(log.iter().any(|l| l.contains("rolled back")), "{log:?}");
    assert_eq!(head_of(&dir), v1, "checkout must roll back to v1");
    assert!(dir.join("plugins/v1.lua").exists());
    assert!(!dir.join("plugins/v2.lua").exists());
    assert_eq!(mare_pkg::read_lock().unwrap().packages["me/sub"].commit, v1);
}

#[test]
fn upgrade_rolls_back_on_incompatible_manifest_and_fresh_failure() {
    if !have_git() {
        return;
    }
    let _g = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = fresh_home();

    let src = tempfile::tempdir().unwrap();
    repo(src.path(), "v1.lua");
    let v1 = head_of(src.path());
    let url = src.path().to_string_lossy().to_string();
    let cfg = serde_json::json!({ "packages": [{ "name": "me/compat", "url": url, "branch": "main" }] });

    mare_pkg::sync(&cfg, &mut |_| ()).unwrap();
    let dir = mare_pkg::checkout_dir(&url);

    // v2 introduces an incompatible mare-pkg.toml requirement.
    std::fs::write(src.path().join("plugins/v2.lua"), "return {}\n").unwrap();
    std::fs::write(src.path().join("mare-pkg.toml"), "requires = \">=99.0\"\n").unwrap();
    git(src.path(), &["-c", "user.name=t", "-c", "user.email=t@t", "add", "."]);
    git(src.path(), &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "v2 incompatible"]);

    let mut log = vec![];
    let err = mare_pkg::upgrade(&cfg, None, &mut |l| log.push(l)).unwrap_err().to_string();
    assert!(err.contains(">=99.0"), "{err}");
    assert!(log.iter().any(|l| l.contains("rolled back")), "{log:?}");
    assert_eq!(head_of(&dir), v1);
    assert!(dir.join("plugins/v1.lua").exists());
    assert!(!dir.join("plugins/v2.lua").exists());
    assert_eq!(mare_pkg::read_lock().unwrap().packages["me/compat"].commit, v1);
    assert_eq!(mare_pkg::installed(&cfg).len(), 1, "original working plugin remains installed");

    // Fresh upgrade on a brand-new incompatible package must remove the partial checkout.
    let bad = tempfile::tempdir().unwrap();
    repo(bad.path(), "bad.lua");
    std::fs::write(bad.path().join("mare-pkg.toml"), "requires = \">=99.0\"\n").unwrap();
    git(bad.path(), &["-c", "user.name=t", "-c", "user.email=t@t", "add", "."]);
    git(bad.path(), &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "bad"]);
    let bad_url = bad.path().to_string_lossy().to_string();
    let bad_cfg = serde_json::json!({ "packages": [{ "name": "me/bad", "url": bad_url }] });
    assert!(mare_pkg::upgrade(&bad_cfg, None, &mut |_| ()).is_err());
    assert!(!mare_pkg::checkout_dir(&bad_url).exists(), "partial fresh checkout must be removed");
    assert!(!mare_pkg::read_lock().unwrap().packages.contains_key("me/bad"));
}

#[test]
fn upgrade_failure_on_fetch_preserves_existing_checkout_and_lock() {
    if !have_git() {
        return;
    }
    let _g = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = fresh_home();

    let src = tempfile::tempdir().unwrap();
    repo(src.path(), "v1.lua");
    let v1 = head_of(src.path());
    let url = src.path().to_string_lossy().to_string();
    let cfg = serde_json::json!({ "packages": [{ "name": "me/gone", "url": url, "branch": "main" }] });

    mare_pkg::sync(&cfg, &mut |_| ()).unwrap();
    let dir = mare_pkg::checkout_dir(&url);

    // Remove the upstream directory so `git fetch` fails.
    drop(src);
    assert!(mare_pkg::upgrade(&cfg, None, &mut |_| ()).is_err());
    assert_eq!(head_of(&dir), v1);
    assert!(dir.join("plugins/v1.lua").exists());
    assert_eq!(mare_pkg::read_lock().unwrap().packages["me/gone"].commit, v1);
}
