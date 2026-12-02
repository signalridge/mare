use super::*;
use crate::effective::health::blocked;
use crate::effective::specs::declared_names;
use crate::spec::{dirs_home, expand_home};

#[test]
fn plugin_manifest_reads_plugin_dependencies_and_ignores_the_old_filename() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(concat!("mare-", "pkg.toml")), "name = 'old'\n").unwrap();
    assert!(manifest(dir.path()).unwrap().is_none());
    std::fs::write(
        dir.path().join("mare-plugin.toml"),
        "name = 'planner'\ncategory = 'agent'\nplugins = ['helper']\n[deps]\nrequired = ['owner/repo']\noptional = ['other/repo']\n",
    )
    .unwrap();
    let manifest = serde_json::to_value(manifest(dir.path()).unwrap().unwrap()).unwrap();
    assert_eq!(manifest["name"], "planner");
    assert_eq!(manifest["category"], "agent");
    assert_eq!(manifest["plugins"], serde_json::json!(["helper"]));
    assert_eq!(manifest["deps"]["required"], serde_json::json!(["owner/repo"]));
    assert_eq!(manifest["deps"]["optional"], serde_json::json!(["other/repo"]));
}

#[test]
fn catalog_uses_manifest_short_names_and_category_is_optional() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let root = crate::extras::catalog::catalog_dir_of(DEFAULT_SOURCE).join("plugins");
    for (dir, body) in [("plan-mode", "name = 'plan-mode'\ncategory = 'agent'\n"), ("helper", "name = 'helper'\n")] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        std::fs::write(root.join(dir).join("mare-plugin.toml"), body).unwrap();
    }
    let items = extras_for(home.path(), &serde_json::json!({})).unwrap();
    let names: Vec<_> = items.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(names, ["helper", "plan-mode"]);
    assert_eq!(items[1].category, "agent");
}

#[test]
fn catalog_rejects_duplicate_names_from_one_source() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let root = crate::extras::catalog::catalog_dir_of(DEFAULT_SOURCE).join("plugins");
    for dir in ["first", "second"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        std::fs::write(root.join(dir).join("mare-plugin.toml"), "name = 'same'\ncategory = 'agent'\n").unwrap();
    }
    let err = extras_for(home.path(), &serde_json::json!({})).unwrap_err().to_string();
    assert!(err.contains("same"), "{err}");
    assert!(err.contains("duplicate"), "{err}");
}

#[test]
fn trust_checkout_detection_rejects_empty_git_directory() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let url = "https://example.com/me/empty.git";
    let dir = checkout_dir(url);
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("keep.txt"), "local data").unwrap();
    let cfg = serde_json::json!({ "packages": [{ "name": "me/empty", "url": url }] });
    assert!(crate::effective::health::needs_install(&cfg));
    let spec = specs(&cfg).remove(0);
    let err = crate::repo::checkout::ensure_clone(&PkgOptions::default(), &spec, &mut |_| {}).unwrap_err();
    assert!(err.to_string().contains("invalid .git"), "{err:#}");
    assert_eq!(std::fs::read_to_string(dir.join("keep.txt")).unwrap(), "local data");
}

#[test]
fn trust_clean_does_not_traverse_an_invalid_git_marker() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let dir = checkout_dir("https://example.com/me/broken.git");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    let nested = dir.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    git_cmd(&nested, &["init", "-q"]);
    let mut lines = vec![];
    clean_only(&serde_json::json!({ "packages": [] }), None, false, &mut |l| lines.push(l)).unwrap();
    assert!(nested.join(".git").is_dir(), "clean removed a repository inside an invalid checkout");
    // kept for its invalid `.git`, not for a dirty status (the old code ran `git status` in it,
    // which fails outside a repository and only looked dirty by accident)
    assert!(
        lines
            .iter()
            .any(|l| l.contains(&format!("kept {} — its .git entry is invalid or inaccessible", dir.display()))),
        "{lines:?}"
    );
}

#[test]
fn specs_parse_targets_subdirs_local_dirs_and_order_dependencies_first() {
    let cfg = serde_json::json!({ "packages": [
        { "name": "a/app", "dependencies": ["b/lib"], "version": "^1.2" },
        { "name": "me/mono", "subdir": "mare", "tag": "v2" },
        { "name": "b/lib", "commit": "abc123" },
        { "dir": "/tmp/local-plugin" },
        { "name": "off/pkg", "enabled": false },
    ]});
    let s = specs(&cfg);
    let names: Vec<&str> = s.iter().map(|x| x.name.as_str()).collect();
    assert_eq!(names, ["b/lib", "a/app", "me/mono", "local-plugin"], "dependency first, disabled dropped");
    assert_eq!(s[1].target, Target::Version("^1.2".into()));
    assert!(s[0].exact_pin(), "a commit is an exact pin");
    assert_eq!(s[2].subdir.as_deref(), Some("mare"));
    assert!(s[2].root().ends_with("me/mono/mare"));
    assert_eq!(s[3].dir.as_deref(), Some(Path::new("/tmp/local-plugin")));
    assert_eq!(s[1].url, "https://github.com/a/app.git");
    assert_eq!(disabled_specs(&cfg).iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["off/pkg"]);
    assert!(declared_names(&cfg).contains("off/pkg"), "a disabled package's lock entry is kept");
}

#[test]
fn pkg_options_short_names_and_unsafe_subdirs() {
    let cfg = serde_json::json!({
        "plugins": { "url_format": "https://gitlab.corp.example/%s.git", "allow_insecure": true, "timeout": 5, "concurrency": 2 },
        "packages": [
            { "name": "group/sub/repo" },
            { "name": "corp@git.example.com:g/r.git" },
            { "name": "x/escape", "subdir": "../../etc" },
        ],
    });
    let o = PkgOptions::from_config(&cfg);
    assert!(o.allow_insecure && o.timeout == Duration::from_secs(5) && o.concurrency == 2);
    let s = specs(&cfg);
    assert_eq!(s.len(), 2, "a subdir leaving the checkout is refused");
    assert_eq!(s[0].url, "https://gitlab.corp.example/group/sub/repo.git");
    assert_eq!(s[1].url, "corp@git.example.com:g/r.git");
    assert_eq!(PkgOptions::from_config(&serde_json::json!({})).timeout, DEFAULT_TIMEOUT);
    assert_eq!(expand_home("~"), dirs_home());
    assert_eq!(expand_home("~/x"), dirs_home().join("x"));
    assert!(source::climbs_out("https://example.com/a/../../b.git"));
    assert!(!source::climbs_out("https://example.com/a/b.git"));
}

#[test]
fn requires_blocks_packages_for_another_mare_version() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("mare-plugin.toml"), "requires = \">=99.0\"\n").unwrap();
    assert!(blocked(d.path()).unwrap().contains("needs mare >=99.0"));
    std::fs::write(d.path().join("mare-plugin.toml"), "requires = \">=0.0.1\"\n").unwrap();
    assert!(blocked(d.path()).is_none());
}

#[test]
fn missing_dependency_and_cycle_surface_in_status_and_doctor() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let dir_c = tempfile::tempdir().unwrap();
    let cfg = serde_json::json!({
        "packages": [
            { "name": "pkg-a", "dir": dir_a.path(), "dependencies": ["pkg-b", "missing-dep"] },
            { "name": "pkg-b", "dir": dir_b.path(), "dependencies": ["pkg-a"] },
            { "name": "pkg-c", "dir": dir_c.path() }
        ]
    });

    let issues = dependency_issues(&cfg);
    assert_eq!(issues.missing.get("pkg-a").map(Vec::as_slice), Some(&["missing-dep".to_string()][..]));
    assert!(!issues.cycles.is_empty(), "expected cycle between pkg-a and pkg-b");

    let doc = doctor_for(&cfg);
    assert!(
        doc.iter().any(|(name, ok, detail)| name == "package dependencies" && !ok && detail.contains("missing-dep"))
    );
    assert!(
        doc.iter().any(|(name, ok, detail)| name == "package dependency cycles" && !ok && detail.contains("pkg-a"))
    );

    let rows = status(&cfg).unwrap();
    let row_a = rows.iter().find(|r| r.name == "pkg-a").unwrap();
    let prob = row_a.problem.as_deref().unwrap_or("");
    assert!(prob.contains("missing dependency: missing-dep"), "{prob}");
    assert!(prob.contains("dependency cycle:"), "{prob}");
}

/// Item 6 (self-written): duplicate package declarations with the same name must be
/// deduplicated (keeping the first) while preserving dependency ordering.
#[test]
fn duplicate_package_declarations_are_deduplicated_by_name() {
    let dir_dep = tempfile::tempdir().unwrap();
    let dir_a1 = tempfile::tempdir().unwrap();
    let dir_a2 = tempfile::tempdir().unwrap();
    let cfg = serde_json::json!({
        "packages": [
            { "name": "dup-pkg", "dir": dir_a1.path(), "dependencies": ["dep-pkg"] },
            { "name": "dep-pkg", "dir": dir_dep.path() },
            { "name": "dup-pkg", "dir": dir_a2.path() }
        ]
    });
    let s = specs(&cfg);
    let names: Vec<&str> = s.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["dep-pkg", "dup-pkg"], "duplicate declaration must be deduplicated");
    assert_eq!(s[1].dir.as_deref(), Some(dir_a1.path()));
}

#[test]
fn manifest_and_resource_dirs_support_custom_declarations() {
    let custom_pkg = tempfile::tempdir().unwrap();
    let default_pkg = tempfile::tempdir().unwrap();

    std::fs::write(
        custom_pkg.path().join("mare-plugin.toml"),
        r#"
name = "custom-pkg"
skills = ["custom/skills", "extra-skills", "../escape", "/abs", "missing"]
prompts = ["my-prompts"]
themes = ["my-themes"]
"#,
    )
    .unwrap();
    for rel in ["skills", "custom/skills", "extra-skills", "my-prompts", "my-themes", "types"] {
        std::fs::create_dir_all(custom_pkg.path().join(rel)).unwrap();
    }
    for kind in ["skills", "prompts", "themes", "types"] {
        std::fs::create_dir_all(default_pkg.path().join(kind)).unwrap();
    }

    let parsed = manifest(custom_pkg.path()).unwrap().unwrap();
    assert_eq!(parsed.skills, vec!["custom/skills", "extra-skills", "../escape", "/abs", "missing"]);
    assert_eq!(parsed.prompts, vec!["my-prompts"]);
    assert_eq!(parsed.themes, vec!["my-themes"]);

    let cfg = serde_json::json!({
        "packages": [
            { "name": "me/custom", "dir": custom_pkg.path() },
            { "name": "me/default", "dir": default_pkg.path() },
        ]
    });

    assert_eq!(
        resource_dirs(&cfg, Some("skills")).unwrap(),
        vec![
            ("me/custom".into(), custom_pkg.path().join("custom/skills")),
            ("me/custom".into(), custom_pkg.path().join("extra-skills")),
            ("me/default".into(), default_pkg.path().join("skills")),
        ]
    );
    assert_eq!(
        resource_dirs(&cfg, Some("prompts")).unwrap(),
        vec![
            ("me/custom".into(), custom_pkg.path().join("my-prompts")),
            ("me/default".into(), default_pkg.path().join("prompts")),
        ]
    );
    assert_eq!(
        resource_dirs(&cfg, Some("themes")).unwrap(),
        vec![
            ("me/custom".into(), custom_pkg.path().join("my-themes")),
            ("me/default".into(), default_pkg.path().join("themes")),
        ]
    );
    assert_eq!(
        resource_dirs(&cfg, Some("types")).unwrap(),
        vec![
            ("me/custom".into(), custom_pkg.path().join("types")),
            ("me/default".into(), default_pkg.path().join("types")),
        ]
    );
    assert!(resource_dirs(&cfg, Some("bogus")).is_err());
}

pub(crate) static TEST_HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn git_cmd(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").current_dir(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_test_repo(dir: &Path, file: &str) -> String {
    std::fs::create_dir_all(dir.join("plugins")).unwrap();
    std::fs::write(dir.join("plugins").join(file), "return { ok = true }\n").unwrap();
    git_cmd(dir, &["init", "-q", "-b", "main"]);
    git_cmd(dir, &["-c", "user.name=t", "-c", "user.email=t@t", "add", "."]);
    git_cmd(dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", file]);
    git_cmd(dir, &["rev-parse", "HEAD"])
}

#[test]
fn checkout_lock_blocks_concurrent_holder_and_cancels_cleanly() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };

    let dir = checkout_dir("https://example.com/me/locked.git");
    let guard = crate::lock::checkout_lock(&dir).unwrap();

    let ready = std::sync::Arc::new(std::sync::Barrier::new(2));
    let ready_worker = ready.clone();
    let token = tokio_util::sync::CancellationToken::new();
    let token_worker = token.clone();
    let dir_worker = dir.clone();

    let handle = std::thread::spawn(move || {
        with_cancel(&token_worker, || {
            ready_worker.wait();
            crate::lock::checkout_lock(&dir_worker).map(|_| ())
        })
    });

    ready.wait();
    token.cancel();
    let err = handle.join().unwrap().unwrap_err().to_string();
    assert!(err.contains("cancelled"), "expected cancellation while waiting for lock, got: {err}");

    drop(guard);
    assert!(crate::lock::checkout_lock(&dir).is_ok(), "lock must be acquirable once released");
}

#[test]
fn update_rolls_back_when_lock_commit_fails() {
    if std::process::Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };

    let src = tempfile::tempdir().unwrap();
    let v1 = init_test_repo(src.path(), "v1.lua");
    let url = src.path().to_string_lossy().to_string();
    let cfg = serde_json::json!({ "packages": [{ "name": "me/p", "url": url, "branch": "main" }] });

    sync(&cfg, &mut |_| ()).unwrap();
    let dir = checkout_dir(&url);
    assert!(dir.join("plugins/v1.lua").exists());

    std::fs::write(src.path().join("plugins/v2.lua"), "return { v2 = true }\n").unwrap();
    git_cmd(src.path(), &["-c", "user.name=t", "-c", "user.email=t@t", "add", "."]);
    git_cmd(src.path(), &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "v2"]);

    *crate::lock::BEFORE_LOCK_COMMIT.lock().unwrap() = Some(Box::new(|| bail!("injected lock write failure")));

    let mut log = vec![];
    let err = update(&cfg, None, false, &mut |l| log.push(l)).unwrap_err().to_string();
    assert!(err.contains("injected lock write failure"), "{err}");
    assert!(log.iter().any(|l| l.contains("rolled back")), "expected rollback log: {log:?}");

    // Checkout and lockfile must both be back at v1.
    assert_eq!(git_cmd(&dir, &["rev-parse", "HEAD"]), v1);
    assert!(dir.join("plugins/v1.lua").exists());
    assert!(!dir.join("plugins/v2.lua").exists());
    assert_eq!(read_lock(&serde_json::json!({})).unwrap().packages["me/p"].commit, v1);
}

#[test]
fn shared_lock_concurrent_refresh_get_and_commit_do_not_deadlock() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };

    let lock = std::sync::Arc::new(crate::lock::SharedLock::new(&serde_json::json!({})).unwrap());
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));

    let l1 = lock.clone();
    let b1 = barrier.clone();
    let t1 = std::thread::spawn(move || {
        for i in 0..32 {
            b1.wait();
            let entry = LockEntry {
                url: format!("https://example.com/me/p{i}.git"),
                commit: format!("deadbeef{i:032}"),
                rev: None,
                branch: Some("main".into()),
                hash: None,
            };
            l1.commit(&format!("me/p{i}"), entry).unwrap();
        }
    });

    let l2 = lock.clone();
    let b2 = barrier.clone();
    let t2 = std::thread::spawn(move || {
        for i in 0..32 {
            b2.wait();
            let _ = l2.refresh_get(&format!("me/p{i}")).unwrap();
        }
    });

    t1.join().unwrap();
    t2.join().unwrap();

    let disk = read_lock(&serde_json::json!({})).unwrap();
    assert_eq!(disk.packages.len(), 32);
}

#[test]
fn pre_checkout_rollback_preserves_existing_dir_without_git() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };

    let o = PkgOptions::default();

    // Pre-existing directory without .git must not be recursively deleted on rollback.
    let existing = home.path().join("existing-no-git");
    std::fs::create_dir_all(&existing).unwrap();
    let keep = existing.join("keep.txt");
    std::fs::write(&keep, "user-data").unwrap();
    let pre_existing = crate::repo::checkout::PreCheckout::capture(&o, existing.clone());
    assert!(pre_existing.dir_existed);
    assert!(!pre_existing.has_git);
    pre_existing.rollback(&o, false, &mut |_| ()).unwrap();
    assert!(existing.exists(), "existing dir without .git must not be removed");
    assert_eq!(std::fs::read_to_string(&keep).unwrap(), "user-data");

    // Newly created directory that did not exist before capture is removed on rollback.
    let fresh = home.path().join("fresh-checkout");
    let pre_fresh = crate::repo::checkout::PreCheckout::capture(&o, fresh.clone());
    assert!(!pre_fresh.dir_existed);
    assert!(!pre_fresh.has_git);
    std::fs::create_dir_all(&fresh).unwrap();
    std::fs::write(fresh.join("partial"), "x").unwrap();
    pre_fresh.rollback(&o, false, &mut |_| ()).unwrap();
    assert!(!fresh.exists(), "fresh partial checkout dir must be removed on rollback");
}

#[test]
fn source_and_spec_security_guards_hold() {
    let flags = crate::source::protocol_flags(false);
    assert!(flags.contains(&"protocol.file.allow=user"), "{flags:?}");
    assert!(
        !flags.iter().any(|f| f.starts_with("protocol.file.allow=") && *f != "protocol.file.allow=user"),
        "{flags:?}"
    );

    assert!(!matches!(crate::source::classify("-oProxyCommand=id:a/b"), crate::source::Source::Url(_)));
    assert!(!matches!(crate::source::classify("user@-host:a/b"), crate::source::Source::Url(_)));
    assert!(crate::source::check("-oProxyCommand=id:a/b", false).is_err());
    assert!(crate::source::check("https://-bad.example/a/b.git", false).is_err());

    assert!(crate::source::has_url_credentials("https://user:pass@example.com/a/b.git"));
    assert_eq!(
        crate::source::strip_url_credentials("https://user:pass@example.com/a/b.git"),
        "https://example.com/a/b.git"
    );

    let o = PkgOptions::default();
    let bad_sub =
        crate::spec::parse_any(&serde_json::json!({"url": "https://example.com/a/b.git", "subdir": "../etc"}), &o);
    assert!(bad_sub.is_none());
    let bad_rev = crate::spec::parse_any(
        &serde_json::json!({"url": "https://example.com/a/b.git", "branch": "--upload-pack=evil"}),
        &o,
    );
    assert!(bad_rev.is_none());
    let bad_commit =
        crate::spec::parse_any(&serde_json::json!({"url": "https://example.com/a/b.git", "commit": "not-hex!"}), &o);
    assert!(bad_commit.is_none());
}

#[test]
fn lock_validation_prunes_stale_refs_and_rejects_bad_entries() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };

    let bad_sha = proj.path().join("bad-sha.json");
    std::fs::write(
        &bad_sha,
        r#"{"version":1,"packages":{"me/p":{"url":"https://example.com/me/p.git","commit":"--bad","hash":"00"}}}"#,
    )
    .unwrap();
    assert!(crate::lock::read_lock_at(&bad_sha).is_err());

    let bad_cred = proj.path().join("bad-cred.json");
    std::fs::write(
        &bad_cred,
        format!(
            r#"{{"version":1,"packages":{{"me/p":{{"url":"https://tok@example.com/me/p.git","commit":"{}","hash":"00"}}}}}}"#,
            "a".repeat(40)
        ),
    )
    .unwrap();
    assert!(crate::lock::read_lock_at(&bad_cred).is_err());

    // Missing referenced lockfile is ignored and pruned when prune_stale=true.
    let checkout = home.path().join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    let own_lock = home.path().join("own-mare-lock.json");
    let stale_lock = proj.path().join("gone-mare-lock.json");
    crate::lock::register_checkout_reference(&checkout, &stale_lock).unwrap();
    let refs_dir = crate::lock::checkout_lock_path(&checkout).with_extension("refs");
    assert!(refs_dir.is_dir(), "ref dir should exist before pruning");
    let sha = "a".repeat(40);
    assert!(crate::lock::other_scope_reference(&checkout, &own_lock, Some(&sha), false).unwrap().is_none());
    assert!(refs_dir.is_dir(), "preview must not mutate .refs");
    assert!(crate::lock::other_scope_reference(&checkout, &own_lock, Some(&sha), true).unwrap().is_none());
    assert!(!refs_dir.exists(), "stale ref should be pruned");
}

#[test]
fn clean_protects_unpushed_local_commits_on_branch_and_detached_head() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };

    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };

    let bare = remote.path().join("upstream.git");
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--bare", "-b", "main"]);
    let seed = remote.path().join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-b", "main"]);
    std::fs::write(seed.join("README.md"), "hi\n").unwrap();
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-m", "init"]);
    git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&seed, &["push", "-u", "origin", "main"]);

    let url = "https://example.com/me/demo.git";
    let cfg = serde_json::json!({});
    let checkout_dir = crate::checkout_dir(url);
    std::fs::create_dir_all(checkout_dir.parent().unwrap()).unwrap();
    git(remote.path(), &["clone", bare.to_str().unwrap(), checkout_dir.to_str().unwrap()]);

    // 1. Unpushed commit on a local branch
    std::fs::write(checkout_dir.join("local.txt"), "local\n").unwrap();
    git(&checkout_dir, &["add", "local.txt"]);
    git(&checkout_dir, &["commit", "-m", "unpushed branch commit"]);

    let mut logs = Vec::new();
    crate::ops::clean::remove_unused(&cfg, false, &mut |line| logs.push(line)).unwrap();
    assert!(checkout_dir.exists(), "unpushed branch checkout must not be deleted: {logs:?}");
    assert!(logs.iter().any(|l| l.contains("local-only commits")), "{logs:?}");

    // 2. Unpushed commit on detached HEAD
    logs.clear();
    git(&checkout_dir, &["checkout", "--detach", "HEAD"]);
    crate::ops::clean::remove_unused(&cfg, false, &mut |line| logs.push(line)).unwrap();
    assert!(checkout_dir.exists(), "unpushed detached HEAD checkout must not be deleted: {logs:?}");
    assert!(logs.iter().any(|l| l.contains("local-only commits")), "{logs:?}");
}

#[test]
fn clean_protects_isolated_detached_head_and_tag_only_commits() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };

    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };

    let bare = remote.path().join("upstream.git");
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--bare", "-b", "main"]);
    let seed = remote.path().join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-b", "main"]);
    std::fs::write(seed.join("README.md"), "hi\n").unwrap();
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-m", "init"]);
    git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&seed, &["push", "-u", "origin", "main"]);

    let url = "https://example.com/me/tag-demo.git";
    let cfg = serde_json::json!({});
    let checkout_dir = crate::checkout_dir(url);
    std::fs::create_dir_all(checkout_dir.parent().unwrap()).unwrap();
    git(remote.path(), &["clone", bare.to_str().unwrap(), checkout_dir.to_str().unwrap()]);

    // 1. Isolated detached-HEAD commit: `main` stays at `origin/main` so `--branches --not --remotes` is 0.
    git(&checkout_dir, &["checkout", "--detach", "origin/main"]);
    std::fs::write(checkout_dir.join("detached.txt"), "detached\n").unwrap();
    git(&checkout_dir, &["add", "detached.txt"]);
    git(&checkout_dir, &["commit", "-m", "isolated detached commit"]);

    let mut logs = Vec::new();
    crate::ops::clean::remove_unused(&cfg, false, &mut |line| logs.push(line)).unwrap();
    assert!(checkout_dir.exists(), "isolated detached-HEAD commit must not be deleted: {logs:?}");
    assert!(logs.iter().any(|l| l.contains("local-only commits")), "{logs:?}");

    // 2. Tag-only local commit: tag the detached commit, then return HEAD to `origin/main` so
    //    both `--branches --not --remotes` and `HEAD --not --remotes` are 0; only `--tags` reaches it.
    git(&checkout_dir, &["tag", "-a", "local-save", "-m", "keep me"]);
    git(&checkout_dir, &["checkout", "--detach", "origin/main"]);

    logs.clear();
    crate::ops::clean::remove_unused(&cfg, false, &mut |line| logs.push(line)).unwrap();
    assert!(checkout_dir.exists(), "tag-only local commit must not be deleted: {logs:?}");
    assert!(logs.iter().any(|l| l.contains("local-only commits")), "{logs:?}");
}

#[test]
fn clean_preserves_concurrently_reacquired_checkout_reference() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    let proj_a = tempfile::tempdir().unwrap();
    let proj_b = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };

    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };

    let seed = remote.path().join("pkg");
    std::fs::create_dir_all(seed.join("plugins")).unwrap();
    std::fs::write(seed.join("plugins/p.lua"), "return {}\n").unwrap();
    git(&seed, &["init", "-b", "main"]);
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-m", "init"]);

    let url = seed.to_string_lossy().to_string();
    let cfg_a_with = serde_json::json!({
        "__plugin_project_dir": proj_a.path().join(".mare").to_string_lossy().to_string(),
        "packages": [{ "name": "me/shared", "url": url, "branch": "main", "project_lock": true }],
    });
    let cfg_a_empty = serde_json::json!({
        "__plugin_project_dir": proj_a.path().join(".mare").to_string_lossy().to_string(),
        "packages": [],
    });
    let cfg_b_with = serde_json::json!({
        "__plugin_project_dir": proj_b.path().join(".mare").to_string_lossy().to_string(),
        "packages": [{ "name": "me/shared", "url": url, "branch": "main", "project_lock": true }],
    });

    // Both projects A and B initially install and reference the shared checkout.
    crate::ops::sync::sync(&cfg_a_with, &mut |_| ()).unwrap();
    crate::ops::sync::sync(&cfg_b_with, &mut |_| ()).unwrap();

    let checkout = crate::checkout_dir(&url);
    let lock_a = crate::lock_path(&cfg_a_with);
    let lock_b = crate::lock_path(&cfg_b_with);

    // Simulate project A removing `me/shared` and running `clean`, while between `clean`
    // dropping `_lock_guard` and acquiring `checkout_lock`, project A concurrently runs `sync`
    // again and re-registers `lock_a`'s checkout reference.
    let cfg_a_readd = cfg_a_with.clone();
    *crate::ops::clean::BEFORE_UNREGISTER_CHECKOUT_REF.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(Box::new(move || {
            crate::ops::sync::sync(&cfg_a_readd, &mut |_| ()).unwrap();
        }));

    crate::ops::clean::remove_unused(&cfg_a_empty, false, &mut |_| ()).unwrap();

    // Now project A's lockfile STILL references `checkout`, so `other_scope_reference` from B
    // (checking against a different commit) MUST still see project A's `.refs` record!
    let other_commit = "0".repeat(40);
    let ref_a = crate::lock::other_scope_reference(&checkout, &lock_b, Some(&other_commit), false).unwrap();
    assert_eq!(
        ref_a.as_deref(),
        Some(lock_a.as_path()),
        "concurrently re-acquired shared checkout reference must not be unregistered by stale clean"
    );
}

#[test]
fn unchanged_startup_reuses_package_integrity_checks() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };

    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };

    let seed = remote.path().join("pkg-hash");
    std::fs::create_dir_all(seed.join("plugins")).unwrap();
    std::fs::write(seed.join("plugins/p.lua"), "return { name = 'p' }\n").unwrap();
    git(&seed, &["init", "-b", "main"]);
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-m", "init"]);

    let url = seed.to_string_lossy().to_string();
    let cfg = serde_json::json!({
        "packages": [{ "name": "me/pkg-hash", "url": url, "branch": "main" }],
    });
    crate::ops::sync::sync(&cfg, &mut |_| ()).unwrap();

    let before = crate::verify_hash_call_count();
    let cache = crate::IntegrityCache::new();
    crate::with_integrity_cache(&cache, || {
        let needs = crate::needs_install(&cfg);
        assert!(!needs);
        let notices = crate::install_missing(&cfg, &mut |_| ());
        assert!(notices.is_empty(), "{notices:?}");
        let probs = crate::problems(&cfg);
        assert!(probs.is_empty(), "{probs:?}");
        let inst = crate::installed(&cfg);
        assert_eq!(inst.len(), 1);
    });
    let after = crate::verify_hash_call_count();
    let calls = after - before;
    eprintln!("unchanged startup phases verify_hash calls: {calls}");
    assert_eq!(calls, 1, "expected 1 verify_hash call across unchanged startup phases, got {calls}");
}

#[test]
fn integrity_cache_recomputes_after_invalidation_and_checkout_mutation() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };

    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };

    let seed = remote.path().join("pkg-inv");
    std::fs::create_dir_all(seed.join("plugins")).unwrap();
    std::fs::write(seed.join("plugins/p.lua"), "return { name = 'p' }\n").unwrap();
    git(&seed, &["init", "-b", "main"]);
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-m", "v1"]);
    let rev1 = String::from_utf8(
        std::process::Command::new("git").current_dir(&seed).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    let url = seed.to_string_lossy().to_string();
    let cfg = serde_json::json!({
        "packages": [{ "name": "me/pkg-inv", "url": url, "branch": "main" }],
    });
    crate::ops::sync::sync(&cfg, &mut |_| ()).unwrap();

    let checkout = crate::checkout_dir(&url);
    let cache = crate::IntegrityCache::new();
    let base = crate::verify_hash_call_count();
    let status_base = crate::worktree_status_call_count();
    crate::with_integrity_cache(&cache, || {
        assert!(!crate::needs_install(&cfg));
        assert!(crate::problems(&cfg).is_empty());
        assert_eq!(crate::installed(&cfg).len(), 1);
        let _ = crate::status(&cfg);
        let _ = crate::package_provenance(&cfg, "me/pkg-inv", None);
    });
    assert_eq!(crate::verify_hash_call_count() - base, 1);
    assert_eq!(
        crate::worktree_status_call_count() - status_base,
        1,
        "IntegrityCache scope must invoke git status only once across hash verify, status, and provenance"
    );

    // Explicit checkout invalidation triggers fresh verification on next read.
    cache.invalidate_checkout(&checkout);
    crate::with_integrity_cache(&cache, || {
        assert!(crate::problems(&cfg).is_empty());
        assert_eq!(crate::installed(&cfg).len(), 1);
        let _ = crate::status(&cfg);
    });
    assert_eq!(crate::verify_hash_call_count() - base, 2);
    assert_eq!(crate::worktree_status_call_count() - status_base, 2);

    // A checkout mutation (updating to a new commit) within the same cache scope invalidates
    // cached HEAD/hash entries and avoids returning stale results.
    std::fs::write(seed.join("plugins/p.lua"), "return { name = 'p2' }\n").unwrap();
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-m", "v2"]);
    let rev2 = String::from_utf8(
        std::process::Command::new("git").current_dir(&seed).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    assert_ne!(rev1, rev2);

    crate::with_integrity_cache(&cache, || {
        assert!(!crate::needs_install(&cfg));
        crate::ops::update::update(&cfg, None, false, &mut |_| ()).unwrap();
        let locked = crate::read_lock(&cfg).unwrap();
        assert_eq!(locked.packages["me/pkg-inv"].commit, rev2);
        assert!(!crate::needs_install(&cfg));
        assert_eq!(crate::installed(&cfg).len(), 1);
    });
    assert!(
        crate::verify_hash_call_count() - base >= 3,
        "mutation inside IntegrityCache scope must re-verify after invalidation"
    );
}

#[test]
fn case_insensitive_checkout_identity_preserves_refs_and_remote_url_casing() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let proj_a = tempfile::tempdir().unwrap();
    let proj_b = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let _ci_guard = crate::lock::set_case_insensitive_for_test(true);

    let url_upper = "https://GitHub.com/OrgName/CaseRepo.git";
    let url_lower = "https://github.com/orgname/caserepo.git";
    assert_eq!(crate::source::strip_url_credentials(url_upper), url_upper, "remote URL casing must not be lowercased");

    let dir_upper = crate::checkout_dir(url_upper);
    let dir_lower = crate::checkout_dir(url_lower);
    assert!(dir_upper.ends_with("github.com/OrgName/CaseRepo"));
    assert!(dir_lower.ends_with("github.com/orgname/caserepo"));
    assert!(crate::lock::same_checkout_dir(&dir_upper, &dir_lower));
    assert_eq!(crate::lock::checkout_lock_path(&dir_upper), crate::lock::checkout_lock_path(&dir_lower));

    // Materialize a real git checkout at `dir_upper` while project A holds a lock entry with
    // `url_upper` (preserving original URL case) and project B checks via `dir_lower`.
    std::fs::create_dir_all(&dir_upper).unwrap();
    let init = std::process::Command::new("git").current_dir(&dir_upper).args(["init", "-b", "main"]).output().unwrap();
    assert!(init.status.success());

    let lock_a = proj_a.path().join(".mare/mare-lock.json");
    let lock_b = proj_b.path().join(".mare/mare-lock.json");
    let commit = "1".repeat(40);
    let mut lf_a = crate::LockFile::default();
    lf_a.packages.insert(
        "OrgName/CaseRepo".into(),
        crate::LockEntry {
            url: url_upper.into(),
            commit: commit.clone(),
            rev: Some("main".into()),
            branch: Some("main".into()),
            hash: None,
        },
    );
    crate::lock::write_lock(&lock_a, &lf_a).unwrap();
    crate::lock::register_checkout_reference(&dir_upper, &lock_a).unwrap();

    // Another scope querying with `dir_lower` sees `lock_a`'s reference and does not prune it.
    let found = crate::lock::other_scope_reference(&dir_lower, &lock_b, None, true).unwrap();
    assert_eq!(found.as_deref(), Some(lock_a.as_path()));

    // Scope B cleaning with no packages must keep `dir_upper` because of scope A's reference.
    let cfg_b_empty = serde_json::json!({
        "__plugin_project_dir": proj_b.path().join(".mare").to_string_lossy().to_string(),
        "packages": [],
    });
    let mut logs = Vec::new();
    crate::ops::clean::remove_unused(&cfg_b_empty, false, &mut |l| logs.push(l)).unwrap();
    assert!(dir_upper.exists(), "shared checkout preserved across case-folded identity: {logs:?}");
    assert_eq!(
        crate::lock::read_lock_at(&lock_a).unwrap().packages["OrgName/CaseRepo"].url,
        url_upper,
        "remote URL in lockfile must preserve original casing"
    );
}

#[test]
fn legacy_raw_refs_are_preserved_by_other_scope_clean_and_unregister_if_unused() {
    use sha2::{Digest, Sha256};

    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let proj_a = tempfile::tempdir().unwrap();
    let proj_b = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let _ci_guard = crate::lock::set_case_insensitive_for_test(true);

    let url_upper = "https://github.com/LegacyOrg/LegacyRepo.git";
    let url_lower = "https://github.com/legacyorg/legacyrepo.git";
    let dir_upper = crate::checkout_dir(url_upper);
    let dir_lower = crate::checkout_dir(url_lower);
    std::fs::create_dir_all(&dir_upper).unwrap();
    let init = std::process::Command::new("git").current_dir(&dir_upper).args(["init", "-b", "main"]).output().unwrap();
    assert!(init.status.success());

    let lock_a = proj_a.path().join(".mare/mare-lock.json");
    let lock_b = proj_b.path().join(".mare/mare-lock.json");
    let commit = "2".repeat(40);
    let mut lf_a = crate::LockFile::default();
    lf_a.packages.insert(
        "LegacyOrg/LegacyRepo".into(),
        crate::LockEntry {
            url: url_upper.into(),
            commit,
            rev: Some("main".into()),
            branch: Some("main".into()),
            hash: None,
        },
    );
    crate::lock::write_lock(&lock_a, &lf_a).unwrap();

    // Seed pre-upgrade legacy `.refs` directory keyed by raw `dir_upper` & raw `lock_a` string.
    let raw_checkout_hex = hex::encode(Sha256::digest(dir_upper.to_string_lossy().as_bytes()));
    let raw_lock_hex = hex::encode(Sha256::digest(lock_a.to_string_lossy().as_bytes()));
    let legacy_refs_dir = mare_shared::paths::packages_dir().join(".locks").join(format!("{raw_checkout_hex}.refs"));
    std::fs::create_dir_all(&legacy_refs_dir).unwrap();
    let legacy_ref_file = legacy_refs_dir.join(raw_lock_hex);
    std::fs::write(
        &legacy_ref_file,
        serde_json::json!({ "version": crate::lock::CHECKOUT_REFERENCE_VERSION, "lockfile": lock_a }).to_string(),
    )
    .unwrap();
    assert_ne!(
        legacy_refs_dir,
        crate::lock::checkout_lock_path(&dir_lower).with_extension("refs"),
        "normalized `.refs` dir differs from legacy raw `.refs` dir"
    );

    // Other-scope lookup (even with case-insensitive canonical key differing from legacy raw dir)
    // must see legacy `.refs`.
    let found = crate::lock::other_scope_reference(&dir_upper, &lock_b, None, true).unwrap();
    assert_eq!(found.as_deref(), Some(lock_a.as_path()));
    assert!(legacy_ref_file.exists());

    // Scope B cleaning must preserve `dir_upper`.
    let cfg_b_empty = serde_json::json!({
        "__plugin_project_dir": proj_b.path().join(".mare").to_string_lossy().to_string(),
        "packages": [],
    });
    crate::ops::clean::remove_unused(&cfg_b_empty, false, &mut |_| ()).unwrap();
    assert!(dir_upper.exists(), "clean must preserve checkout referenced by legacy `.refs`");

    // Once `lock_a` drops the package, `unregister_checkout_reference_if_unused` cleans legacy `.refs`.
    crate::lock::unregister_checkout_reference_if_unused(&dir_upper, &lock_a).unwrap();
    assert!(legacy_ref_file.exists(), "still-referenced lockfile keeps legacy `.refs`");
    crate::lock::write_lock(&lock_a, &crate::LockFile::default()).unwrap();
    crate::lock::unregister_checkout_reference_if_unused(&dir_upper, &lock_a).unwrap();
    assert!(!legacy_ref_file.exists(), "unused legacy `.refs` file must be removed");
    assert!(!legacy_refs_dir.exists(), "empty legacy `.refs` directory must be pruned");

    // On Unix, also verify symlink-aliased MARE_HOME resolves back to legacy canonical `.refs`.
    #[cfg(unix)]
    {
        drop(_ci_guard);
        let alias_root = tempfile::tempdir().unwrap();
        let home_link = alias_root.path().join("home-link");
        std::os::unix::fs::symlink(home.path(), &home_link).unwrap();
        unsafe { std::env::set_var("MARE_HOME", &home_link) };

        let alias_dir = crate::checkout_dir(url_upper);
        let canon_dir = dunce::canonicalize(&dir_upper).unwrap();
        let legacy_canon_hex = hex::encode(Sha256::digest(canon_dir.to_string_lossy().as_bytes()));
        let legacy_canon_refs =
            mare_shared::paths::packages_dir().join(".locks").join(format!("{legacy_canon_hex}.refs"));
        std::fs::create_dir_all(&legacy_canon_refs).unwrap();
        let lock_a_canon_hex = hex::encode(Sha256::digest(lock_a.to_string_lossy().as_bytes()));
        let legacy_canon_file = legacy_canon_refs.join(lock_a_canon_hex);
        crate::lock::write_lock(&lock_a, &lf_a).unwrap();
        std::fs::write(
            &legacy_canon_file,
            serde_json::json!({ "version": crate::lock::CHECKOUT_REFERENCE_VERSION, "lockfile": lock_a }).to_string(),
        )
        .unwrap();

        let found_alias = crate::lock::other_scope_reference(&alias_dir, &lock_b, None, false).unwrap();
        assert_eq!(found_alias.as_deref(), Some(lock_a.as_path()));
        crate::lock::write_lock(&lock_a, &crate::LockFile::default()).unwrap();
        crate::lock::unregister_checkout_reference_if_unused(&alias_dir, &lock_a).unwrap();
        assert!(!legacy_canon_file.exists());
        assert!(!legacy_canon_refs.exists());
    }
}

#[test]
fn pre_checkout_capture_reads_live_head_over_stale_integrity_cache_and_rolls_back() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };

    let git = |dir: &std::path::Path, args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let seed = remote.path().join("pkg-live");
    std::fs::create_dir_all(seed.join("plugins")).unwrap();
    std::fs::write(seed.join("plugins/p.lua"), "return { name = 'v1' }\n").unwrap();
    git(&seed, &["init", "-b", "main"]);
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-m", "v1"]);
    let rev1 = git(&seed, &["rev-parse", "HEAD"]);

    std::fs::write(seed.join("plugins/p.lua"), "return { name = 'v2' }\n").unwrap();
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-m", "v2"]);
    let rev2 = git(&seed, &["rev-parse", "HEAD"]);
    assert_ne!(rev1, rev2);

    let url = seed.to_string_lossy().to_string();
    let cfg = serde_json::json!({
        "packages": [{ "name": "me/pkg-live", "url": url, "rev": rev1 }],
    });
    crate::ops::sync::sync(&cfg, &mut |_| ()).unwrap();
    let checkout = crate::checkout_dir(&url);
    let o = crate::PkgOptions::from_config(&cfg);

    let cache = crate::IntegrityCache::new();
    crate::with_integrity_cache(&cache, || {
        // Pre-populate cache with HEAD=rev1 and HashCheck::Ok before external repo mutation.
        assert!(!crate::needs_install(&cfg));
        assert_eq!(crate::installed(&cfg).len(), 1);

        // Simulate another process checking out rev2 behind our unlocked IntegrityCache.
        git(&checkout, &["fetch", "--quiet", "origin"]);
        git(&checkout, &["checkout", "--quiet", "--detach", &rev2]);

        // PreCheckout::capture must ignore stale cached `rev1` and record live `rev2`.
        let pre = crate::repo::checkout::PreCheckout::capture(&o, checkout.clone());
        assert_eq!(pre.head.as_deref(), Some(rev2.as_str()));

        // Move checkout to rev1 as if an in-progress op changed HEAD, then fail & roll back.
        let _ = crate::repo::checkout::checkout(&o, &checkout, &rev1, false).unwrap();
        let rb = pre.handle_result(Err(anyhow::anyhow!("boom")), &o, false, &mut |_| ());
        assert!(rb.is_err());

        // Rollback restored live pre-op `rev2`, and `needs_install` no longer trusts stale `rev1`.
        assert_eq!(crate::repo::checkout::head(&o, &checkout).as_deref(), Some(rev2.as_str()));
        assert!(crate::needs_install(&cfg), "stale cache must be invalidated so rev2 != locked rev1");
    });
}

#[test]
fn repair_lock_acquires_checkout_locks_in_deterministic_order_and_avoids_deadlock() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let proj_ab = tempfile::tempdir().unwrap();
    let proj_ba = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };

    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };

    let seed_a = remote.path().join("repo-a");
    let seed_b = remote.path().join("repo-b");
    for (seed, name) in [(&seed_a, "a"), (&seed_b, "b")] {
        std::fs::create_dir_all(seed.join("plugins")).unwrap();
        std::fs::write(seed.join("plugins/init.lua"), format!("return {{ name = '{name}' }}\n")).unwrap();
        git(seed, &["init", "-b", "main"]);
        git(seed, &["add", "."]);
        git(seed, &["commit", "-m", "init"]);
    }

    let url_a = seed_a.to_string_lossy().to_string();
    let url_b = seed_b.to_string_lossy().to_string();
    let cfg_ab = serde_json::json!({
        "__plugin_project_dir": proj_ab.path().join(".mare").to_string_lossy().to_string(),
        "packages": [
            { "name": "me/a", "url": url_a, "branch": "main", "project_lock": true },
            { "name": "me/b", "url": url_b, "branch": "main", "project_lock": true },
        ],
    });
    let cfg_ba = serde_json::json!({
        "__plugin_project_dir": proj_ba.path().join(".mare").to_string_lossy().to_string(),
        "packages": [
            { "name": "me/b", "url": url_b, "branch": "main", "project_lock": true },
            { "name": "me/a", "url": url_a, "branch": "main", "project_lock": true },
        ],
    });

    assert_eq!(
        crate::ops::restore::sorted_repair_checkout_dirs(&crate::specs(&cfg_ab)),
        crate::ops::restore::sorted_repair_checkout_dirs(&crate::specs(&cfg_ba)),
        "checkout lock order must be independent of spec declaration order"
    );

    crate::ops::sync::sync(&cfg_ab, &mut |_| ()).unwrap();
    crate::ops::sync::sync(&cfg_ba, &mut |_| ()).unwrap();

    // Concurrently run repair_lock with opposite spec declaration orders.
    std::thread::scope(|s| {
        let t1 = s.spawn(|| {
            for _ in 0..10 {
                let _ = std::fs::write(crate::lock_path(&cfg_ab), "{corrupt");
                crate::ops::restore::repair_lock(&cfg_ab).unwrap();
            }
        });
        let t2 = s.spawn(|| {
            for _ in 0..10 {
                let _ = std::fs::write(crate::lock_path(&cfg_ba), "{corrupt");
                crate::ops::restore::repair_lock(&cfg_ba).unwrap();
            }
        });
        t1.join().unwrap();
        t2.join().unwrap();
    });
}

#[test]
fn legacy_third_spelling_refs_preserved_while_unrelated_canonical_refs_untouched() {
    use sha2::{Digest, Sha256};

    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let proj_a = tempfile::tempdir().unwrap();
    let proj_b = tempfile::tempdir().unwrap();
    let proj_other = tempfile::tempdir().unwrap();
    let proj_corrupt = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let _ci_guard = crate::lock::set_case_insensitive_for_test(true);

    let url_disk = "https://github.com/LegacyOrg/LegacyRepo.git";
    let url_query = "https://github.com/legacyorg/legacyrepo.git";
    let url_third = "https://github.com/LEGACYorg/legacyREPO.git";
    let dir_disk = crate::checkout_dir(url_disk);
    let dir_query = crate::checkout_dir(url_query);
    let dir_third = crate::checkout_dir(url_third);
    std::fs::create_dir_all(&dir_disk).unwrap();
    let init = std::process::Command::new("git").current_dir(&dir_disk).args(["init", "-b", "main"]).output().unwrap();
    assert!(init.status.success());

    let lock_a = proj_a.path().join(".mare/mare-lock.json");
    let lock_b = proj_b.path().join(".mare/mare-lock.json");
    let commit = "3".repeat(40);
    let mut lf_a = crate::LockFile::default();
    lf_a.packages.insert(
        "LegacyOrg/LegacyRepo".into(),
        crate::LockEntry {
            url: url_third.into(),
            commit: commit.clone(),
            rev: Some("main".into()),
            branch: Some("main".into()),
            hash: None,
        },
    );
    crate::lock::write_lock(&lock_a, &lf_a).unwrap();

    // Seed pre-upgrade legacy `.refs` under a third raw spelling `dir_third` (not in `checkout_reference_dirs(&dir_query)`).
    let third_hex = hex::encode(Sha256::digest(dir_third.to_string_lossy().as_bytes()));
    let lock_a_hex = hex::encode(Sha256::digest(lock_a.to_string_lossy().as_bytes()));
    let legacy_third_refs = mare_shared::paths::packages_dir().join(".locks").join(format!("{third_hex}.refs"));
    std::fs::create_dir_all(&legacy_third_refs).unwrap();
    let legacy_third_file = legacy_third_refs.join(lock_a_hex);
    std::fs::write(
        &legacy_third_file,
        serde_json::json!({ "version": crate::lock::CHECKOUT_REFERENCE_VERSION, "lockfile": lock_a }).to_string(),
    )
    .unwrap();

    // Also create an unrelated canonical checkout/lockfile + an unrelated corrupt lockfile in `.locks`.
    let unrelated_url = "https://github.com/other/pkg.git";
    let unrelated_dir = crate::checkout_dir(unrelated_url);
    let lock_unrelated = proj_other.path().join(".mare/mare-lock.json");
    let mut lf_other = crate::LockFile::default();
    lf_other.packages.insert(
        "other/pkg".into(),
        crate::LockEntry {
            url: unrelated_url.into(),
            commit: "4".repeat(40),
            rev: Some("main".into()),
            branch: Some("main".into()),
            hash: None,
        },
    );
    crate::lock::write_lock(&lock_unrelated, &lf_other).unwrap();
    crate::lock::register_checkout_reference(&unrelated_dir, &lock_unrelated).unwrap();
    let unrelated_refs = crate::lock::checkout_lock_path(&unrelated_dir).with_extension("refs");

    let corrupt_dir = crate::checkout_dir("https://github.com/broken/pkg.git");
    let lock_corrupt = proj_corrupt.path().join(".mare/mare-lock.json");
    std::fs::create_dir_all(lock_corrupt.parent().unwrap()).unwrap();
    std::fs::write(&lock_corrupt, "{not valid json").unwrap();
    crate::lock::register_checkout_reference(&corrupt_dir, &lock_corrupt).unwrap();

    // Querying via `dir_query` must find `lock_a` via fallback scan, ignore corrupt lockfile,
    // and leave `unrelated_refs` intact.
    let found = crate::lock::other_scope_reference(&dir_query, &lock_b, None, true).unwrap();
    assert_eq!(found.as_deref(), Some(lock_a.as_path()));
    assert!(legacy_third_file.exists());
    assert!(unrelated_refs.exists());

    // Scope B cleaning must preserve `dir_disk` and keep `unrelated_refs`.
    let cfg_b_empty = serde_json::json!({
        "__plugin_project_dir": proj_b.path().join(".mare").to_string_lossy().to_string(),
        "packages": [],
    });
    crate::ops::clean::remove_unused(&cfg_b_empty, false, &mut |_| ()).unwrap();
    assert!(dir_disk.exists(), "clean must preserve checkout referenced by third-spelling legacy `.refs`");
    assert!(unrelated_refs.exists(), "unrelated canonical `.refs` must remain untouched");

    // `unregister_checkout_reference_if_unused` keeps ref while active, then cleans it when dropped.
    crate::lock::unregister_checkout_reference_if_unused(&dir_query, &lock_a).unwrap();
    assert!(legacy_third_file.exists());
    crate::lock::write_lock(&lock_a, &crate::LockFile::default()).unwrap();
    crate::lock::unregister_checkout_reference_if_unused(&dir_query, &lock_a).unwrap();
    assert!(!legacy_third_file.exists(), "unused third-spelling legacy `.refs` file must be removed");
    assert!(!legacy_third_refs.exists(), "empty third-spelling legacy `.refs` dir must be pruned");
    assert!(unrelated_refs.exists(), "unrelated canonical `.refs` must stay intact after cleanup");
}

#[test]
fn clean_removes_legacy_refs_when_deleting_unreferenced_checkout() {
    use sha2::{Digest, Sha256};

    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let proj_stale = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let _ci_guard = crate::lock::set_case_insensitive_for_test(true);

    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };

    let seed = remote.path().join("LegacyCleanRepo");
    let bare = remote.path().join("LegacyCleanRepo.git");
    std::fs::create_dir_all(seed.join("plugins")).unwrap();
    std::fs::write(seed.join("plugins/p.lua"), "return {}\n").unwrap();
    git(&seed, &["init", "-b", "main"]);
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-m", "init"]);
    git(remote.path(), &["init", "--bare", bare.to_str().unwrap()]);
    git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&seed, &["push", "-u", "origin", "main"]);

    let url = "https://example.com/LegacyOrg/LegacyCleanRepo.git";
    let dir_on_disk = crate::checkout_dir(url);
    std::fs::create_dir_all(dir_on_disk.parent().unwrap()).unwrap();
    git(remote.path(), &["clone", bare.to_str().unwrap(), dir_on_disk.to_str().unwrap()]);
    assert!(dir_on_disk.exists());

    // Seed a pre-delete raw `.refs` directory whose lockfile is empty, plus a third-spelling
    // fallback `.refs` directory pointing to a missing lockfile.
    let raw_hex = hex::encode(Sha256::digest(dir_on_disk.to_string_lossy().as_bytes()));
    let pre_delete_legacy_refs = mare_shared::paths::packages_dir().join(".locks").join(format!("{raw_hex}.refs"));
    std::fs::create_dir_all(&pre_delete_legacy_refs).unwrap();
    let stale_lock = proj_stale.path().join(".mare/mare-lock.json");
    crate::lock::write_lock(&stale_lock, &crate::LockFile::default()).unwrap();
    let stale_ref = pre_delete_legacy_refs.join(hex::encode(Sha256::digest(stale_lock.to_string_lossy().as_bytes())));
    std::fs::write(
        &stale_ref,
        serde_json::json!({ "version": crate::lock::CHECKOUT_REFERENCE_VERSION, "lockfile": stale_lock }).to_string(),
    )
    .unwrap();

    // Also seed a third-spelling fallback `.refs` pointing to a missing lockfile.
    let missing_lock = proj_stale.path().join(".mare/missing-lock.json");
    let third_hex = hex::encode(Sha256::digest(b"legacy/third/spelling/CleanRepo"));
    let fallback_refs = mare_shared::paths::packages_dir().join(".locks").join(format!("{third_hex}.refs"));
    std::fs::create_dir_all(&fallback_refs).unwrap();
    let fallback_ref = fallback_refs.join("stale-missing");
    std::fs::write(
        &fallback_ref,
        serde_json::json!({ "version": crate::lock::CHECKOUT_REFERENCE_VERSION, "lockfile": missing_lock }).to_string(),
    )
    .unwrap();

    let cfg_empty = serde_json::json!({ "packages": [] });
    let mut logs = Vec::new();
    crate::ops::clean::remove_unused(&cfg_empty, false, &mut |l| logs.push(l)).unwrap();

    assert!(!dir_on_disk.exists(), "unreferenced checkout must be deleted: {logs:?}");
    assert!(!pre_delete_legacy_refs.exists(), "pre-delete legacy `.refs` must be removed even after dir removal");
    assert!(!fallback_refs.exists(), "stale fallback legacy `.refs` must be pruned when checkout is deleted");
}

#[test]
fn unregister_multi_package_lock_preserves_remaining_canonical_refs_and_prunes_legacy_a() {
    use sha2::{Digest, Sha256};

    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    let proj_other = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let _ci_guard = crate::lock::set_case_insensitive_for_test(true);

    let url_a_third = "https://github.com/ORGa/repoA.git";
    let url_a_query = "https://github.com/orga/repoa.git";
    let url_b = "https://github.com/OrgB/RepoB.git";
    let dir_a_third = crate::checkout_dir(url_a_third);
    let dir_a_query = crate::checkout_dir(url_a_query);
    let dir_b = crate::checkout_dir(url_b);
    let lock = proj.path().join(".mare/mare-lock.json");
    let other_lock = proj_other.path().join(".mare/mare-lock.json");

    let mut lf = crate::LockFile::default();
    lf.packages.insert(
        "OrgA/RepoA".into(),
        crate::LockEntry {
            url: url_a_third.into(),
            commit: "a".repeat(40),
            rev: Some("main".into()),
            branch: Some("main".into()),
            hash: None,
        },
    );
    lf.packages.insert(
        "OrgB/RepoB".into(),
        crate::LockEntry {
            url: url_b.into(),
            commit: "b".repeat(40),
            rev: Some("main".into()),
            branch: Some("main".into()),
            hash: None,
        },
    );
    crate::lock::write_lock(&lock, &lf).unwrap();

    // Seed A with a third-spelling legacy `.refs` directory and register B canonically under `lock`.
    let a_third_hex = hex::encode(Sha256::digest(dir_a_third.to_string_lossy().as_bytes()));
    let lock_hex = hex::encode(Sha256::digest(lock.to_string_lossy().as_bytes()));
    let legacy_a_refs = mare_shared::paths::packages_dir().join(".locks").join(format!("{a_third_hex}.refs"));
    std::fs::create_dir_all(&legacy_a_refs).unwrap();
    let legacy_a_file = legacy_a_refs.join(&lock_hex);
    std::fs::write(
        &legacy_a_file,
        serde_json::json!({ "version": crate::lock::CHECKOUT_REFERENCE_VERSION, "lockfile": lock }).to_string(),
    )
    .unwrap();

    crate::lock::register_checkout_reference(&dir_b, &lock).unwrap();
    let canon_b_refs = crate::lock::checkout_lock_path(&dir_b).with_extension("refs");
    assert!(canon_b_refs.is_dir());

    // Drop A from the shared lockfile while keeping B, then unregister A.
    lf.packages.remove("OrgA/RepoA");
    crate::lock::write_lock(&lock, &lf).unwrap();
    crate::lock::unregister_checkout_reference_if_unused(&dir_a_query, &lock).unwrap();

    assert!(!legacy_a_file.exists(), "dropped A's legacy `.refs` file must be removed");
    assert!(!legacy_a_refs.exists(), "empty dropped A legacy `.refs` dir must be pruned");
    assert!(canon_b_refs.is_dir(), "remaining active package B's canonical `.refs` dir must remain intact");
    assert_eq!(
        crate::lock::other_scope_reference(&dir_b, &other_lock, None, false).unwrap().as_deref(),
        Some(lock.as_path()),
        "B must remain discoverable via its canonical `.refs` entry"
    );
}

#[test]
fn concurrent_in_flight_checkout_registration_preserved_by_fallback_scan_and_cleanup() {
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let proj_a = tempfile::tempdir().unwrap();
    let proj_b_in_flight = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };

    let dir_a = crate::checkout_dir("https://github.com/org/repo-a.git");
    let dir_b = crate::checkout_dir("https://github.com/org/repo-b.git");
    let own_lock = proj_a.path().join(".mare/mare-lock.json");
    let lock_in_flight = proj_b_in_flight.path().join(".mare/mare-lock.json");
    crate::lock::write_lock(&own_lock, &crate::LockFile::default()).unwrap();

    // Simulate another worker holding checkout_lock(&dir_b) between register_checkout_reference
    // and writing `lock_in_flight` to disk (so `lock_in_flight` is still `NotFound`).
    let b_lock_guard = crate::lock::checkout_lock(&dir_b).unwrap();
    crate::lock::register_checkout_reference(&dir_b, &lock_in_flight).unwrap();
    assert!(!lock_in_flight.exists());
    let canon_b_refs = crate::lock::checkout_lock_path(&dir_b).with_extension("refs");
    let count_refs = || std::fs::read_dir(&canon_b_refs).map(|it| it.count()).unwrap_or(0);
    assert_eq!(count_refs(), 1);

    // Fallback scan & cleanups for checkout A must not delete the in-flight `.refs` entry for B.
    assert!(crate::lock::other_scope_reference(&dir_a, &own_lock, None, true).unwrap().is_none());
    assert_eq!(count_refs(), 1, "read-only fallback scan must preserve in-flight `.refs`");

    crate::lock::unregister_checkout_reference_if_unused(&dir_a, &own_lock).unwrap();
    assert_eq!(count_refs(), 1, "unregister fallback must skip locked `.refs` dir");

    crate::lock::remove_all_checkout_references_with(&dir_a, &[]);
    assert_eq!(count_refs(), 1, "remove_all fallback must skip locked `.refs` dir");

    // Once the writer commits `lock_in_flight` and drops `checkout_lock(&dir_b)`, B's canonical
    // `.refs` still survives unlocked cleanups of A because it references active package B.
    let mut lf_b = crate::LockFile::default();
    lf_b.packages.insert(
        "org/repo-b".into(),
        crate::LockEntry {
            url: "https://github.com/org/repo-b.git".into(),
            commit: "5".repeat(40),
            rev: Some("main".into()),
            branch: Some("main".into()),
            hash: None,
        },
    );
    crate::lock::write_lock(&lock_in_flight, &lf_b).unwrap();
    drop(b_lock_guard);

    crate::lock::unregister_checkout_reference_if_unused(&dir_a, &own_lock).unwrap();
    crate::lock::remove_all_checkout_references_with(&dir_a, &[]);
    assert_eq!(count_refs(), 1, "committed canonical `.refs` for active B must survive cleanup of A");
}

#[cfg(unix)]
#[test]
fn clean_uses_pre_delete_refs_snapshot_when_symlinked_mare_home_hides_deleted_canon_alias() {
    use sha2::{Digest, Sha256};

    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let real_home = tempfile::tempdir().unwrap();
    let alias_root = tempfile::tempdir().unwrap();
    let alias_home = alias_root.path().join("mare-home");
    std::os::unix::fs::symlink(real_home.path(), &alias_home).unwrap();
    let proj_clean = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", &alias_home) };
    let _ci_guard = crate::lock::set_case_insensitive_for_test(true);

    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };

    let seed = remote.path().join("LegacyPreDeleteRepo");
    let bare = remote.path().join("LegacyPreDeleteRepo.git");
    std::fs::create_dir_all(seed.join("plugins")).unwrap();
    std::fs::write(seed.join("plugins/p.lua"), "return {}\n").unwrap();
    git(&seed, &["init", "-b", "main"]);
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-m", "init"]);
    git(remote.path(), &["init", "--bare", bare.to_str().unwrap()]);
    git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&seed, &["push", "-u", "origin", "main"]);

    let url = "https://example.com/LegacyOrg/LegacyPreDeleteRepo.git";
    let dir_on_disk = crate::checkout_dir(url);
    std::fs::create_dir_all(dir_on_disk.parent().unwrap()).unwrap();
    git(remote.path(), &["clone", bare.to_str().unwrap(), dir_on_disk.to_str().unwrap()]);
    assert!(dir_on_disk.exists());

    // Own lockfile actively holds an unrelated package `other/pkg`, so both `other_scope_reference`
    // (same `own_key`) and post-delete fallback cleanup (`other/pkg` still active) skip this entry.
    let other_url = "https://example.com/other/pkg.git";
    let own_lock = proj_clean.path().join(".mare/mare-lock.json");
    let mut lf = crate::LockFile::default();
    lf.packages.insert(
        "other/pkg".into(),
        crate::LockEntry {
            url: other_url.into(),
            commit: "6".repeat(40),
            rev: Some("main".into()),
            branch: Some("main".into()),
            hash: None,
        },
    );
    crate::lock::write_lock(&own_lock, &lf).unwrap();

    // Seed `sha256(dunce::canonicalize(&dir_on_disk)).refs/<own_lock>` (mixed-case path under `real_home`).
    let canon_p = dunce::canonicalize(&dir_on_disk).unwrap();
    let canon_hex = hex::encode(Sha256::digest(canon_p.to_string_lossy().as_bytes()));
    let canon_refs = mare_shared::paths::packages_dir().join(".locks").join(format!("{canon_hex}.refs"));
    assert_ne!(canon_refs, crate::lock::checkout_lock_path(&dir_on_disk).with_extension("refs"));
    assert!(
        crate::lock::checkout_reference_dirs(&dir_on_disk).contains(&canon_refs),
        "while checkout exists, pre-delete snapshot captures mixed-case canonical path"
    );

    let own_hex =
        hex::encode(Sha256::digest(crate::lock::lockfile_identity_key(&own_lock).to_string_lossy().as_bytes()));
    std::fs::create_dir_all(&canon_refs).unwrap();
    std::fs::write(
        canon_refs.join(own_hex),
        serde_json::json!({ "version": crate::lock::CHECKOUT_REFERENCE_VERSION, "lockfile": own_lock }).to_string(),
    )
    .unwrap();

    let cfg_clean = serde_json::json!({
        "__plugin_project_dir": proj_clean.path().join(".mare").to_string_lossy().to_string(),
        "packages": [
            { "name": "other/pkg", "url": other_url, "project_lock": true }
        ],
    });
    crate::ops::clean::remove_unused(&cfg_clean, false, &mut |_| ()).unwrap();

    assert!(!dir_on_disk.exists(), "unreferenced checkout must be deleted");
    assert!(
        !crate::lock::checkout_reference_dirs(&dir_on_disk).contains(&canon_refs),
        "after deletion, canonicalized symlink alias is no longer discoverable without pre-delete snapshot"
    );
    assert!(!canon_refs.exists(), "pre_delete_refs snapshot must remove `canon_refs` cleanly");
    assert!(crate::lock::read_lock_at(&own_lock).unwrap().packages.contains_key("other/pkg"));
}

#[test]
fn fallback_cleanup_does_not_reuse_stale_lock_cache_across_checkout_locks() {
    use sha2::{Digest, Sha256};

    struct HookReset;
    impl Drop for HookReset {
        fn drop(&mut self) {
            *crate::lock::BEFORE_FALLBACK_REF_LOCK.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
    let _reset = HookReset;
    let _g = TEST_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let proj_a = tempfile::tempdir().unwrap();
    let proj_l = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };

    let dir_a = crate::checkout_dir("https://github.com/org/repo-a.git");
    let url_b = "https://github.com/org/repo-b.git";
    let dir_b = crate::checkout_dir(url_b);
    let own_lock = proj_a.path().join(".mare/mare-lock.json");
    let lock_l = proj_l.path().join(".mare/mare-lock.json");
    crate::lock::write_lock(&own_lock, &crate::LockFile::default()).unwrap();
    crate::lock::write_lock(&lock_l, &crate::LockFile::default()).unwrap();

    let make_lf_b = || {
        let mut lf = crate::LockFile::default();
        lf.packages.insert(
            "org/repo-b".into(),
            crate::LockEntry {
                url: url_b.into(),
                commit: "7".repeat(40),
                rev: Some("main".into()),
                branch: Some("main".into()),
                hash: None,
            },
        );
        lf
    };

    let locks_dir = mare_shared::paths::packages_dir().join(".locks");
    let canon_b_refs = crate::lock::checkout_lock_path(&dir_b).with_extension("refs");
    let x_refs = locks_dir.join("0000stale-x.refs");
    assert!(x_refs < canon_b_refs, "sorted fallback scan must visit X before B");
    let l_hex = hex::encode(Sha256::digest(lock_l.to_string_lossy().as_bytes()));
    let seed_x = || {
        std::fs::create_dir_all(&x_refs).unwrap();
        std::fs::write(
            x_refs.join(&l_hex),
            serde_json::json!({ "version": crate::lock::CHECKOUT_REFERENCE_VERSION, "lockfile": lock_l }).to_string(),
        )
        .unwrap();
    };
    let count_b_refs = || std::fs::read_dir(&canon_b_refs).map(|it| it.count()).unwrap_or(0);

    // Part 1: `remove_all_checkout_references_with` scans X (caching empty `lock_l`), then B
    // finishes committing `lf_b` and releases its lock before A acquires `canon_b_refs`'s lock.
    seed_x();
    let mut b_guard = Some(crate::lock::checkout_lock(&dir_b).unwrap());
    crate::lock::register_checkout_reference(&dir_b, &lock_l).unwrap();
    let target_b_refs = canon_b_refs.clone();
    let target_lock_l = lock_l.clone();
    let commit_b = make_lf_b();
    *crate::lock::BEFORE_FALLBACK_REF_LOCK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move |other| {
        if other == target_b_refs
            && let Some(guard) = b_guard.take()
        {
            crate::lock::write_lock(&target_lock_l, &commit_b).unwrap();
            drop(guard);
        }
    }));

    crate::lock::remove_all_checkout_references_with(&dir_a, &[]);
    assert!(!x_refs.exists(), "stale directory X must be scanned and pruned first");
    assert!(canon_b_refs.is_dir(), "B canonical `.refs` must remain after fresh lock read");
    assert_eq!(count_b_refs(), 1, "B's committed `.refs` entry must survive");

    // Part 2: `unregister_checkout_reference_if_unused` must similarly discard any cached empty
    // `lock_l` from X before evaluating `canon_b_refs` under B's checkout lock.
    *crate::lock::BEFORE_FALLBACK_REF_LOCK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    crate::lock::write_lock(&lock_l, &crate::LockFile::default()).unwrap();
    seed_x();
    let own_hex =
        hex::encode(Sha256::digest(crate::lock::lockfile_identity_key(&own_lock).to_string_lossy().as_bytes()));
    std::fs::write(
        x_refs.join(&own_hex),
        serde_json::json!({ "version": crate::lock::CHECKOUT_REFERENCE_VERSION, "lockfile": own_lock }).to_string(),
    )
    .unwrap();
    let mut b_guard2 = Some(crate::lock::checkout_lock(&dir_b).unwrap());
    crate::lock::register_checkout_reference(&dir_b, &own_lock).unwrap();
    crate::lock::register_checkout_reference(&dir_b, &lock_l).unwrap();
    assert_eq!(count_b_refs(), 2);

    let target_b_refs2 = canon_b_refs.clone();
    let target_lock_l2 = lock_l.clone();
    let commit_b2 = make_lf_b();
    *crate::lock::BEFORE_FALLBACK_REF_LOCK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move |other| {
        if other == target_b_refs2
            && let Some(guard) = b_guard2.take()
        {
            crate::lock::write_lock(&target_lock_l2, &commit_b2).unwrap();
            drop(guard);
        }
    }));

    crate::lock::unregister_checkout_reference_if_unused(&dir_a, &own_lock).unwrap();
    assert!(!x_refs.join(&own_hex).exists(), "X must be scanned and `own_lock` pruned before B");
    assert!(x_refs.join(&l_hex).exists(), "unrelated `lock_l` entry in X stays untouched");
    assert_eq!(count_b_refs(), 2, "canonical B `.refs` dir must not be mutated during A unregister");
}
