use super::*;
use mlua::{Lua, Value};
use std::path::Path;

/// A normalized policy is also fed back into intersections and must retain every restriction.
#[cfg(target_os = "linux")]
#[test]
fn normalized_policy_preserves_replaced_write_roots_and_pinned_reads() {
    let lua = Lua::new();
    let input: Value = lua
        .load(
            r#"return { level = "workspace-write", cwd = "/usr",
        write = { "/usr/share" }, network = true }"#,
        )
        .eval()
        .unwrap();
    let mut policy = Policy::from_lua(&lua, &input, Path::new("/usr")).unwrap().unwrap();
    policy.restrict_read = true;
    policy.reads_pinned = true;
    policy.readable = vec![PathBuf::from("/usr/share")];
    policy.profile = Some("(version 1)(allow default)".into());
    let output = Value::Table(policy.to_lua(&lua).unwrap());
    let restored = Policy::from_lua(&lua, &output, Path::new("/usr")).unwrap().unwrap();
    assert!(!restored.root_writable, "the workspace root was silently re-granted");
    assert_eq!(restored.read_roots(), policy.read_roots(), "the pinned read roots changed");
    assert_eq!(restored.profile, policy.profile, "the session-level profile disappeared");
    assert!(!restored.can_write(Path::new("/usr/mare-roundtrip-probe")));
    assert!(restored.can_write(Path::new("/usr/share/mare-roundtrip-probe")));
}
