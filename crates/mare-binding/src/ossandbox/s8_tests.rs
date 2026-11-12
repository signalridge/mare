//! S8 deny-read policy behavior. These use real paths and do not assume a sandbox backend.

use super::*;
use mlua::{Lua, Value};
use std::path::Path;

fn make(lua: &Lua, cwd: &Path, paths: &[&str]) -> mlua::Result<Policy> {
    let t = lua.create_table()?;
    t.set("level", "workspace-write")?;
    t.set("network", true)?;
    t.set("deny_read", paths.to_vec())?;
    Ok(Policy::from_lua(lua, &Value::Table(t), cwd)?.unwrap())
}

#[test]
fn explicit_denies_override_readable_and_writable_and_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let secret = tmp.path().join("secret");
    std::fs::create_dir(&secret).unwrap();
    std::fs::write(secret.join("token"), "secret").unwrap();
    let lua = Lua::new();
    let p = make(&lua, tmp.path(), &["secret"]).unwrap();
    assert!(!p.can_read(&secret.join("token")));
    assert!(!p.can_write(&secret.join("token")));
    assert!(!p.can_write(tmp.path()), "an ancestor rename must not move the denied subtree");
    assert!(p.can_read(&tmp.path().join("secret-sibling")));
    assert!(p.can_write(&tmp.path().join("secret-sibling")));
    assert!(p.required().iter().any(|c| c.name() == "fs_deny_read"));
    let restored = Policy::from_lua(&lua, &Value::Table(p.to_lua(&lua).unwrap()), tmp.path()).unwrap().unwrap();
    assert!(!restored.can_read(&secret.join("token")));
}

#[test]
fn fs_read_acceptance_does_not_accept_deny_read() {
    let caps = Cap::parse_accept("fs_read").unwrap();
    assert!(caps.iter().all(|c| c.name() != "fs_deny_read"));
    assert_eq!(Cap::parse_accept("fs_deny_read").unwrap().len(), 1);
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("secret")).unwrap();
    let p = make(&Lua::new(), tmp.path(), &["secret"]).unwrap();
    assert!(p.missing(Backend::Landlock { partial: false }).iter().any(|c| c.name() == "fs_deny_read"));
}

#[test]
fn missing_paths_are_never_dropped_and_require_the_deny_dimension() {
    let tmp = tempfile::tempdir().unwrap();
    let lua = Lua::new();
    let p = make(&lua, tmp.path(), &["later"]);
    // Rejecting an unresolved path is a valid fail-closed result. If accepted, it must remain
    // represented and cause a capability gap instead of becoming an apparently full policy.
    if let Ok(p) = p {
        assert!(p.required().iter().any(|c| c.name() == "fs_deny_read"));
        std::fs::create_dir(tmp.path().join("later")).unwrap();
        assert!(!p.can_read(&tmp.path().join("later/token")));
    }
}

#[test]
fn denies_survive_intersection_and_approved_unconfined_escalation() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("a")).unwrap();
    std::fs::create_dir(tmp.path().join("b")).unwrap();
    let lua = Lua::new();
    let a = make(&lua, tmp.path(), &["a"]).unwrap();
    let b = make(&lua, tmp.path(), &["b"]).unwrap();
    let both = a.intersect(&b);
    assert!(!both.can_read(&tmp.path().join("a/x")));
    assert!(!both.can_read(&tmp.path().join("b/x")));
    let kept = deny_read::decide(None, Some(a), false).expect("deny-read must retain the sandbox");
    assert!(!kept.can_read(&tmp.path().join("a/x")));
}

#[test]
fn empty_input_is_not_silently_dropped() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(make(&Lua::new(), tmp.path(), &[""]).is_err());
}

#[test]
fn real_symlinks_and_dotdot_follow_kernel_path_order() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("outer/target");
    std::fs::create_dir_all(&target).unwrap();
    symlink(&target, tmp.path().join("link")).unwrap();
    let lua = Lua::new();
    let p = make(&lua, tmp.path(), &["link/.."]).unwrap();
    assert!(!p.can_read(&tmp.path().join("outer/target/secret")));
    assert!(p.can_read(&tmp.path().join("sibling")));
}

#[test]
fn a_symlink_retarget_or_replacement_fails_closed() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    let link = tmp.path().join("link");
    symlink(&a, &link).unwrap();
    let p = make(&Lua::new(), tmp.path(), &["link"]).unwrap();
    std::fs::remove_file(&link).unwrap();
    symlink(&b, &link).unwrap();
    assert!(p.revalidate().is_err());
    assert!(!p.can_read(&b.join("secret")));
}

#[test]
fn an_escalation_cannot_accept_a_session_deny_gap() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("secret")).unwrap();
    let lua = Lua::new();
    let session = make(&lua, tmp.path(), &["secret"]).unwrap();
    let t = lua.create_table().unwrap();
    t.set("network", true).unwrap();
    t.set("accept_partial", vec!["fs_deny_read"]).unwrap();
    let escalation = Policy::from_lua(&lua, &Value::Table(t), tmp.path()).unwrap().unwrap();
    let kept = deny_read::decide(Some(escalation), Some(session), false).unwrap();
    assert!(kept.accept_partial.iter().all(|c| c.name() != "fs_deny_read"));
    assert!(!kept.can_read(&tmp.path().join("secret/data")));
}
