use super::*;
use crate::effective::health::blocked;
use crate::effective::specs::declared_names;
use crate::spec::{dirs_home, expand_home};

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
        "pkg": { "url_format": "https://gitlab.corp.example/%s.git", "allow_insecure": true, "timeout": 5, "concurrency": 2 },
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
    std::fs::write(d.path().join("mare-pkg.toml"), "requires = \">=99.0\"\n").unwrap();
    assert!(blocked(d.path()).unwrap().contains("needs mare >=99.0"));
    std::fs::write(d.path().join("mare-pkg.toml"), "requires = \">=0.0.1\"\n").unwrap();
    assert!(blocked(d.path()).is_none());
}
