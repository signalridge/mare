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

    mare_pkg::sync(&cfg(a.path())).unwrap();
    let pkg = mare_pkg::installed(&cfg(a.path())).remove(0);
    assert!(pkg.dir.join("plugins/from_a.lua").exists());

    // the config now points at B: upgrade must check out B and lock B
    mare_pkg::upgrade(&cfg(b.path()), None).unwrap();
    assert!(pkg.dir.join("plugins/from_b.lua").exists(), "still running the old repository's code");
    assert!(!pkg.dir.join("plugins/from_a.lua").exists());
    let lock = mare_pkg::read_lock().unwrap();
    let e = &lock.packages["me/pkg"];
    assert_eq!(e.url, b.path().to_string_lossy());
    let head = Command::new("git").current_dir(&pkg.dir).args(["rev-parse", "HEAD"]).output().unwrap();
    assert_eq!(e.commit, String::from_utf8_lossy(&head.stdout).trim());

    // and sync after a source change (no upgrade) also follows the new source
    mare_pkg::sync(&cfg(a.path())).unwrap();
    assert!(pkg.dir.join("plugins/from_a.lua").exists());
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
    mare_pkg::sync(&cfg(None)).unwrap();
    let first = mare_pkg::read_lock().unwrap().packages["me/p"].commit.clone();
    let second = commit(src.path(), "v2.lua");
    // sync restores the lock; it never advances
    mare_pkg::sync(&cfg(None)).unwrap();
    assert_eq!(mare_pkg::read_lock().unwrap().packages["me/p"].commit, first);
    // upgrade advances
    mare_pkg::upgrade(&cfg(None), None).unwrap();
    assert_eq!(mare_pkg::read_lock().unwrap().packages["me/p"].commit, second);
    // rev = "=<commit>": sync checks it out (init.lua's rev wins, noted); upgrade skips it
    let pin = format!("={first}");
    mare_pkg::sync(&cfg(Some(&pin))).unwrap();
    assert_eq!(mare_pkg::read_lock().unwrap().packages["me/p"].commit, first);
    commit(src.path(), "v3.lua");
    mare_pkg::upgrade(&cfg(Some(&pin)), None).unwrap();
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
        ("sync", mare_pkg::sync(&cfg)),
        ("upgrade", mare_pkg::upgrade(&cfg, None)),
        ("list", mare_pkg::list(&cfg)),
        ("clean", mare_pkg::remove_unused(&cfg)),
    ] {
        let e = r.expect_err(what).to_string();
        assert!(e.contains("corrupt"), "{what}: {e}");
    }
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), "{ not json", "never treated as empty or rewritten");
}

#[test]
fn local_changes_or_a_hash_mismatch_refuse_to_deploy() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let _g = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let src = tempfile::tempdir().unwrap();
    repo(src.path(), "a.lua");
    let cfg = serde_json::json!({ "packages": [{ "name": "me/h", "url": src.path().to_string_lossy() }] });
    mare_pkg::sync(&cfg).unwrap();
    let lock = mare_pkg::read_lock().unwrap();
    assert!(lock.packages["me/h"].hash.is_some(), "the content hash is recorded");
    let dir = mare_pkg::installed(&cfg).remove(0).dir;
    // a locally edited checkout is not deployed
    std::fs::write(dir.join("plugins/a.lua"), "return { tampered = true }\n").unwrap();
    let e = mare_pkg::sync(&cfg).expect_err("local changes").to_string();
    assert!(e.contains("local changes"), "{e}");
    git(&dir, &["checkout", "--", "."]);
    // a lock whose recorded hash doesn't match the checked-out content is refused
    let p = mare_shared::paths::lock_file();
    let text = std::fs::read_to_string(&p).unwrap();
    let h = lock.packages["me/h"].hash.clone().unwrap();
    std::fs::write(&p, text.replace(&h, &"0".repeat(h.len()))).unwrap();
    let e = mare_pkg::sync(&cfg).expect_err("hash mismatch").to_string();
    assert!(e.contains("does not match the lock"), "{e}");
}
