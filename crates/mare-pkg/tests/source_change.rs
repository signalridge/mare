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

#[test]
fn source_change_moves_checkout() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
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
    let lock = mare_pkg::read_lock();
    let e = &lock.packages["me/pkg"];
    assert_eq!(e.url, b.path().to_string_lossy());
    let head = Command::new("git").current_dir(&pkg.dir).args(["rev-parse", "HEAD"]).output().unwrap();
    assert_eq!(e.commit, String::from_utf8_lossy(&head.stdout).trim());

    // and sync after a source change (no upgrade) also follows the new source
    mare_pkg::sync(&cfg(a.path())).unwrap();
    assert!(pkg.dir.join("plugins/from_a.lua").exists());
}
