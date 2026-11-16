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
    let (ok, line) = deny_read::explicit_capability_line(Backend::Landlock { partial: false }, &[Cap::FsRead]);
    assert!(!ok && line.contains("fs_deny_read") && line.contains("PARTIAL"));
}

#[test]
fn full_access_table_cannot_silently_discard_denies() {
    let lua = Lua::new();
    let t = lua.create_table().unwrap();
    t.set("level", "danger-full-access").unwrap();
    t.set("deny_read", vec!["secret"]).unwrap();
    assert!(Policy::from_lua(&lua, &Value::Table(t), Path::new("/")).is_err());
}

#[cfg(target_os = "linux")]
fn env_truthy(key: &str) -> bool {
    std::env::var(key).is_ok_and(|v| !v.is_empty() && v != "0")
}

#[cfg(target_os = "linux")]
fn require_bwrap_or_skip(test_name: &str) -> bool {
    if backend() == Backend::Bwrap {
        return true;
    }
    let reason = format!("SKIPPED[capability=bwrap]: {test_name} (backend is {})", backend().name());
    assert!(!env_truthy("MARE_TEST_REQUIRE_BWRAP"), "MARE_TEST_REQUIRE_BWRAP is set, refusing silent skip: {reason}");
    eprintln!("{reason}");
    false
}

#[cfg(target_os = "linux")]
fn require_unshare_or_skip(test_name: &str, args: &[&str]) -> bool {
    let probe = std::process::Command::new("unshare").args(args).arg("true").output();
    if probe.as_ref().is_ok_and(|o| o.status.success()) {
        return true;
    }
    let detail = match probe {
        Ok(o) => format!("status={}, stderr={}", o.status, String::from_utf8_lossy(&o.stderr).trim()),
        Err(e) => format!("exec error: {e}"),
    };
    let reason = format!("SKIPPED[capability=unshare]: {test_name} (unshare {} unavailable: {detail})", args.join(" "));
    assert!(
        !env_truthy("MARE_TEST_REQUIRE_UNSHARE") && !env_truthy("MARE_TEST_REQUIRE_BWRAP"),
        "MARE_TEST_REQUIRE_UNSHARE/MARE_TEST_REQUIRE_BWRAP is set, refusing silent skip: {reason}"
    );
    eprintln!("{reason}");
    false
}

#[cfg(target_os = "linux")]
#[test]
fn strict_spawn_refuses_and_explicit_partial_is_reported() {
    if !require_bwrap_or_skip("strict_spawn_refuses_and_explicit_partial_is_reported") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("secret"), "secret").unwrap();
    let mut p = make(&Lua::new(), tmp.path(), &["secret"]).unwrap().with_level(Level::ReadOnly).unwrap();
    assert!(Prepared::from_policy(p.clone(), tmp.path()).err().unwrap().to_string().contains("fs_deny_read"));
    p.accept_partial.push(Cap::FsDenyRead);
    let prepared = Prepared::from_policy(p, tmp.path()).unwrap();
    let lua = Lua::new();
    let report = prepared.report(&lua).unwrap();
    assert_eq!(report.get::<String>("enforcement").unwrap(), "partial");
    assert!(
        report
            .get::<mlua::Table>("unavailable")
            .unwrap()
            .sequence_values::<String>()
            .any(|v| v.unwrap() == "fs_deny_read")
    );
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

#[test]
fn session_acceptance_does_not_weaken_additional_strict_denies() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("session")).unwrap();
    std::fs::create_dir(tmp.path().join("nested")).unwrap();
    let lua = Lua::new();
    let mut session = make(&lua, tmp.path(), &["session"]).unwrap();
    session.accept_partial.push(Cap::FsDenyRead);
    let nested = make(&lua, tmp.path(), &["nested"]).unwrap();
    let kept = deny_read::decide(Some(nested), Some(session), false).unwrap();
    assert_eq!(kept.deny_read.len(), 2);
    assert!(!kept.accept_partial.contains(&Cap::FsDenyRead));
}

#[test]
fn unresolved_entries_are_partial_and_do_not_drop_resolved_masks() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("secret"), "hidden").unwrap();
    let p = make(&Lua::new(), tmp.path(), &["secret", "later"]).unwrap();
    assert!(p.missing(Backend::Bwrap).contains(&Cap::FsDenyRead));
    assert!(!p.can_read(&tmp.path().join("secret")));
    std::fs::write(tmp.path().join("later"), "created later").unwrap();
    assert!(!p.can_read(&tmp.path().join("later")));
    let args = p.bwrap_args(tmp.path());
    assert!(args.windows(3).any(|w| w == ["--ro-bind", "/dev/null", &tmp.path().join("secret").to_string_lossy()]));
    assert!(!args.windows(3).any(|w| w == ["--ro-bind", "/dev/null", &tmp.path().join("later").to_string_lossy()]));
}

#[test]
fn seatbelt_unresolved_denies_do_not_become_global_rules() {
    let tmp = tempfile::tempdir().unwrap();
    let lua = Lua::new();
    let mut empty = make(&lua, tmp.path(), &[]).unwrap();
    let mut unresolved = make(&lua, tmp.path(), &["later"]).unwrap();
    assert!(unresolved.missing(Backend::Seatbelt).contains(&Cap::FsDenyRead));
    assert_eq!(unresolved.seatbelt(None), empty.seatbelt(None));
    std::fs::create_dir(tmp.path().join("later")).unwrap();
    assert_eq!(unresolved.seatbelt(None), empty.seatbelt(None));
    assert!(unresolved.missing(Backend::Seatbelt).contains(&Cap::FsDenyRead));
    empty.restrict_read = true;
    unresolved.restrict_read = true;
    assert_eq!(unresolved.seatbelt(None), empty.seatbelt(None));
}

#[test]
fn seatbelt_mixed_denies_keep_only_resolved_path_rules() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("secret"), "hidden").unwrap();
    let lua = Lua::new();
    let resolved = make(&lua, tmp.path(), &["secret"]).unwrap();
    let mixed = make(&lua, tmp.path(), &["secret", "later"]).unwrap();
    assert_eq!(mixed.seatbelt(None), resolved.seatbelt(None));
    assert!(mixed.seatbelt(None).contains(&format!("(subpath \"{}\")", tmp.path().join("secret").display())));
    assert!(mixed.missing(Backend::Seatbelt).contains(&Cap::FsDenyRead));
}

#[test]
fn seatbelt_denies_follow_read_grants_and_raw_profiles_remain_partial() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("secret"), "hidden").unwrap();
    let mut p = make(&Lua::new(), tmp.path(), &["secret"]).unwrap();
    p.restrict_read = true;
    let profile = p.seatbelt(None);
    assert!(profile.rfind("(deny file-read*").unwrap() > profile.rfind("(allow file-read*").unwrap());
    assert!(profile.contains(&format!("(subpath \"{}\")", tmp.path().join("secret").display())));
    p.profile = Some("(version 1)\n(allow default)".into());
    assert_eq!(p.seatbelt(None), p.profile.clone().unwrap());
    assert!(p.missing(Backend::Seatbelt).contains(&Cap::FsDenyRead));
}

#[cfg(target_os = "linux")]
#[cfg(target_os = "linux")]
#[test]
fn bwrap_masks_files_and_directories_after_all_binds() {
    if !require_bwrap_or_skip("bwrap_masks_files_and_directories_after_all_binds") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("private/nested")).unwrap();
    std::fs::write(tmp.path().join("private/nested/token"), "directory secret").unwrap();
    std::fs::write(tmp.path().join("secret"), "file secret").unwrap();
    std::fs::write(tmp.path().join("sibling"), "visible").unwrap();
    let p = make(&Lua::new(), tmp.path(), &["private", "private/nested", "secret"]).unwrap();
    let mut args = p.bwrap_args_with(tmp.path(), Some(&[&tmp.path().join("sibling")]));
    let script = "test ! -s secret && test ! -e private/nested/token && test \"$(cat sibling)\" = visible";
    args.extend(["/bin/sh".into(), "-c".into(), script.into()]);
    let output = std::process::Command::new("bwrap").args(&args).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(p.missing(Backend::Bwrap).contains(&Cap::FsDenyRead));
}

fn run_with_mare_home_subprocess(env_key: &str, test_name: &str, marker: &str) {
    let ws = tempfile::tempdir().unwrap();
    let mare_home = ws.path().join("mare-home");
    std::fs::create_dir_all(&mare_home).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("ossandbox::s8_tests::{test_name}"), "--nocapture"])
        .env(env_key, ws.path())
        .env("MARE_HOME", &mare_home)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{test_name} child failed: status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status,
    );
    for line in stderr.lines().filter(|l| l.contains("SKIPPED")) {
        eprintln!("{line}");
    }
    assert!(
        stdout.contains(marker),
        "{test_name} child did not complete assertions (missing {marker}):\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_masks_host_token_dir_even_when_token_created_after_start() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    const CHILD: &str = "MARE_TEST_BWRAP_CREATED_AFTER_START";
    let Ok(ws_str) = std::env::var(CHILD) else {
        if !require_bwrap_or_skip("bwrap_masks_host_token_dir_even_when_token_created_after_start") {
            return;
        }
        run_with_mare_home_subprocess(
            CHILD,
            "bwrap_masks_host_token_dir_even_when_token_created_after_start",
            "CREATED_AFTER_START_VERIFIED",
        );
        return;
    };
    assert_eq!(backend(), Backend::Bwrap, "child must run under bwrap backend");
    let ws = std::path::Path::new(&ws_str);
    assert!(Backend::Bwrap.caps().contains(&Cap::FsHostProtect), "bwrap must declare fs_host_protect after probe");

    let token_file = mare_shared::paths::host_token_file();
    let host_dir = token_file.parent().unwrap().to_path_buf();
    let temp_token_file = host_dir.join(".token.1234.tmp");
    let state_dir = host_dir.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&state_dir).unwrap();
    let control_file = state_dir.join("control.txt");
    std::fs::write(&control_file, "control-visible").unwrap();
    assert!(!token_file.exists(), "token file must not exist before sandbox starts");

    let p = make(&Lua::new(), ws, &[]).unwrap();
    let mut args = p.bwrap_args(ws);
    args.extend([
        "--".into(),
        "/bin/sh".into(),
        "-c".into(),
        "echo READY; read _; echo CTRL=$(cat \"$1\" 2>&1); cat \"$2\" 2>&1 || echo TOK_DENIED; cat \"$3\" 2>&1 || echo TMP_DENIED".into(),
        "sh".into(),
        control_file.to_string_lossy().into_owned(),
        token_file.to_string_lossy().into_owned(),
        temp_token_file.to_string_lossy().into_owned(),
    ]);

    let mut child = Command::new("bwrap")
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut ready = String::new();
    stdout.read_line(&mut ready).unwrap();
    assert_eq!(ready.trim(), "READY", "sandboxed process must start before token creation");

    // Now create the token file AND a rotation temp file on the host while the sandbox is running.
    std::fs::write(&token_file, "host-secret-created-after-sandbox-start").unwrap();
    std::fs::write(&temp_token_file, "host-temp-secret-created-after-sandbox-start").unwrap();

    // Release the sandboxed process to read the control file and attempt reading both secret files.
    child.stdin.take().unwrap().write_all(b"go\n").unwrap();

    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stdout, &mut rest).unwrap();
    let _status = child.wait().unwrap();

    assert!(rest.contains("CTRL=control-visible"), "control file in bound workspace must be readable: {rest:?}");
    assert!(rest.contains("TOK_DENIED"), "token file must be unreadable: {rest:?}");
    assert!(rest.contains("TMP_DENIED"), "rotation temp file must be unreadable: {rest:?}");
    assert!(
        !rest.contains("host-secret-created-after-sandbox-start"),
        "sandboxed process leaked host token created after start: {rest:?}"
    );
    assert!(
        !rest.contains("host-temp-secret-created-after-sandbox-start"),
        "sandboxed process leaked rotation temp token created after start: {rest:?}"
    );
    println!("CREATED_AFTER_START_VERIFIED");
}

#[test]
fn host_token_ancestors_are_readable_while_token_dir_and_files_are_unreadable() {
    const CHILD: &str = "MARE_TEST_HOST_TOKEN_ANCESTORS";
    let Ok(ws_str) = std::env::var(CHILD) else {
        run_with_mare_home_subprocess(
            CHILD,
            "host_token_ancestors_are_readable_while_token_dir_and_files_are_unreadable",
            "HOST_TOKEN_ANCESTORS_VERIFIED",
        );
        return;
    };
    let ws = std::path::Path::new(&ws_str);
    let mare_home = ws.join("mare-home");

    let token_file = mare_shared::paths::host_token_file();
    let host_dir = token_file.parent().unwrap();
    let state_dir = host_dir.parent().unwrap();
    std::fs::create_dir_all(host_dir).unwrap();
    std::fs::write(&token_file, "secret").unwrap();

    let p = make(&Lua::new(), ws, &[]).unwrap();
    assert!(p.deny_read.is_empty(), "host token protection must not populate explicit deny_read");
    assert!(p.can_read(ws), "workspace ancestor of token dir must remain readable");
    assert!(p.can_read(&mare_home), "MARE_HOME ancestor of token dir must remain readable");
    assert!(p.can_read(state_dir), "state ancestor of token dir must remain readable");
    assert!(!p.can_read(host_dir), "token dir itself must be unreadable");
    assert!(!p.can_read(&token_file), "token file must be unreadable");
    assert!(!p.can_read(&host_dir.join(".token.999.tmp")), "rotation temp file must be unreadable");
    assert!(!p.can_write(ws), "ancestor write/rename must remain blocked");
    println!("HOST_TOKEN_ANCESTORS_VERIFIED");
}

#[cfg(target_os = "linux")]
fn spawn_landlock_wrapped(wrapped: super::prepared::Wrapped, cwd: &std::path::Path) -> std::process::Output {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(&wrapped.prog);
    cmd.args(&wrapped.args).current_dir(cwd).env_clear();
    for (k, v) in &wrapped.env {
        cmd.env(k, v);
    }
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    let landlock = wrapped.landlock.clone();
    let filter = wrapped.socket_block.any().then(|| super::seccomp_filter(wrapped.socket_block).unwrap());
    // SAFETY: `child_restrict` only invokes Landlock/prctl syscalls in the child before exec.
    unsafe {
        cmd.pre_exec(move || super::child_restrict(landlock.as_ref(), filter.as_deref()));
    }
    cmd.output().unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_masks_preexisting_host_token_and_temp_while_control_readable() {
    const CHILD: &str = "MARE_TEST_BWRAP_PREEXISTING";
    let Ok(ws_str) = std::env::var(CHILD) else {
        if !require_bwrap_or_skip("bwrap_masks_preexisting_host_token_and_temp_while_control_readable") {
            return;
        }
        run_with_mare_home_subprocess(
            CHILD,
            "bwrap_masks_preexisting_host_token_and_temp_while_control_readable",
            "PREEXISTING_TOKEN_VERIFIED",
        );
        return;
    };
    assert_eq!(backend(), Backend::Bwrap, "child must run under bwrap backend");
    let ws = std::path::Path::new(&ws_str);

    let token_file = mare_shared::paths::host_token_file();
    let host_dir = token_file.parent().unwrap().to_path_buf();
    let temp_token_file = host_dir.join(".token.preexisting.tmp");
    let state_dir = host_dir.parent().unwrap().to_path_buf();
    mare_shared::private::create_dir_all(&host_dir).unwrap();
    std::fs::write(&token_file, "preexisting-secret").unwrap();
    std::fs::write(&temp_token_file, "preexisting-temp-secret").unwrap();
    let control_file = state_dir.join("control.txt");
    std::fs::write(&control_file, "control-visible").unwrap();

    let p = make(&Lua::new(), ws, &[]).unwrap();
    let prepared = Prepared::from_policy(p, ws).unwrap();
    let wrapped = prepared.wrap(
        "/bin/sh",
        &[
            "-c".into(),
            "echo CTRL=$(cat \"$1\" 2>&1); cat \"$2\" 2>&1 || echo TOK_DENIED; cat \"$3\" 2>&1 || echo TMP_DENIED; \
             ls \"$4\" >/dev/null 2>&1 && echo ANCESTOR_LISTABLE; \
             mv \"$5\" \"$4/host-moved\" 2>&1 || echo RENAME_DENIED"
                .into(),
            "sh".into(),
            control_file.to_string_lossy().into_owned(),
            token_file.to_string_lossy().into_owned(),
            temp_token_file.to_string_lossy().into_owned(),
            state_dir.to_string_lossy().into_owned(),
            host_dir.to_string_lossy().into_owned(),
        ],
    );
    let out = std::process::Command::new(&wrapped.prog).args(&wrapped.args).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "bwrap failed: {out:?}");
    assert!(stdout.contains("CTRL=control-visible"), "control must be readable: {stdout:?}");
    assert!(stdout.contains("TOK_DENIED"), "token must be unreadable: {stdout:?}");
    assert!(stdout.contains("TMP_DENIED"), "temp token must be unreadable: {stdout:?}");
    assert!(stdout.contains("ANCESTOR_LISTABLE"), "state ancestor must be listable: {stdout:?}");
    assert!(stdout.contains("RENAME_DENIED"), "renaming host dir must be denied: {stdout:?}");
    assert!(!stdout.contains("preexisting-secret"), "leaked token: {stdout:?}");
    assert!(!stdout.contains("preexisting-temp-secret"), "leaked temp token: {stdout:?}");
    println!("PREEXISTING_TOKEN_VERIFIED");
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_refuses_when_protected_host_dir_creation_fails() {
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "MARE_TEST_BWRAP_DIR_CREATION_FAILS";
    let Ok(ws_str) = std::env::var(CHILD) else {
        if !require_bwrap_or_skip("bwrap_refuses_when_protected_host_dir_creation_fails") {
            return;
        }
        run_with_mare_home_subprocess(
            CHILD,
            "bwrap_refuses_when_protected_host_dir_creation_fails",
            "DIR_CREATION_FAILS_VERIFIED",
        );
        return;
    };
    assert_eq!(backend(), Backend::Bwrap, "child must run under bwrap backend");
    let ws = std::path::Path::new(&ws_str);
    let state_dir = ws.join("mare-home/state");
    std::fs::create_dir_all(&state_dir).unwrap();
    struct PermGuard(std::path::PathBuf);
    impl Drop for PermGuard {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }
    let _perm_guard = PermGuard(state_dir.clone());

    // Make <state> read-only so creating <state>/host fails (W1).
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let p = make(&Lua::new(), ws, &[]).unwrap();
    let err = Prepared::from_policy(p, ws).err().unwrap().to_string();
    assert!(err.contains(super::SANDBOX_INSUFFICIENT), "expected SANDBOX_INSUFFICIENT, got: {err}");
    assert!(err.contains("fs_host_protect"), "expected fs_host_protect in error, got: {err}");
    println!("DIR_CREATION_FAILS_VERIFIED");
}

#[cfg(target_os = "linux")]
#[test]
fn fs_host_protect_gates_landlock_and_winacl_when_token_exists() {
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "MARE_TEST_LANDLOCK_HOST_PROTECT";
    if let Ok(ws_str) = std::env::var(CHILD) {
        let ws = std::path::PathBuf::from(ws_str);
        let token_file = mare_shared::paths::host_token_file();
        let host_dir = token_file.parent().unwrap().to_path_buf();
        let p = make(&Lua::new(), &ws, &[]).unwrap().with_level(Level::ReadOnly).unwrap();

        if backend() == Backend::None {
            eprintln!("SKIPPED: fs_host_protect_gates_landlock_and_winacl_when_token_exists (landlock unavailable)");
            std::process::exit(42);
        }
        assert!(matches!(backend(), Backend::Landlock { .. }));
        assert!(!backend().caps().contains(&Cap::FsHostProtect));

        // 1. Token absent -> policy does not require fs_host_protect, real restricted command runs
        //    and cannot write inside ReadOnly workspace.
        assert_eq!(
            super::protected::secret_status(&super::protected::host_protected()[0]),
            super::protected::SecretStatus::Absent
        );
        assert!(!p.required().contains(&Cap::FsHostProtect));
        let prep_absent = Prepared::from_policy(p.clone(), &ws).unwrap();
        assert_ne!(prep_absent.report(&Lua::new()).unwrap().get::<String>("enforcement").unwrap(), "partial");
        let denied_file = ws.join("readonly_denied.txt");
        let cmd_absent = format!("echo ABSENT_OK; touch {} && echo WROTE_UNEXPECTED", denied_file.display());
        let out_absent = spawn_landlock_wrapped(prep_absent.wrap("/bin/sh", &["-c".into(), cmd_absent]), &ws);
        assert!(!out_absent.status.success(), "ReadOnly write must fail: {out_absent:?}");
        assert!(String::from_utf8_lossy(&out_absent.stdout).contains("ABSENT_OK"));
        assert!(!String::from_utf8_lossy(&out_absent.stdout).contains("WROTE_UNEXPECTED"));
        assert!(!denied_file.exists());

        // 2. Producer gate and rotate_host_token_with_partial refuse without explicit accept_partial, writing NO files.
        let err = super::protected::producer_gate(false).unwrap_err();
        assert!(err.contains("fs_host_protect"), "{err}");
        let rot_err = crate::http_serve::rotate_host_token_with_partial(false).unwrap_err();
        assert!(rot_err.contains("fs_host_protect"), "{rot_err}");
        assert!(!host_dir.exists(), "producer refusal must not create host dir");
        assert!(super::protected::producer_gate(true).is_ok());
        assert!(crate::http_serve::rotate_host_token_with_partial(true).is_ok());
        assert!(token_file.exists());
        std::fs::remove_dir_all(&host_dir).unwrap();

        // 3. Unreadable empty host_dir (W3 Unknown) -> treated as Present -> refuses unless accepted.
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::set_permissions(&host_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(
            super::protected::secret_status(&super::protected::host_protected()[0]),
            super::protected::SecretStatus::Unknown
        );
        assert!(p.required().contains(&Cap::FsHostProtect));
        let err_unknown = Prepared::from_policy(p.clone(), &ws).err().unwrap().to_string();
        assert!(err_unknown.contains("fs_host_protect"), "{err_unknown}");
        std::fs::set_permissions(&host_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        // 4. Once token exists, policy requires fs_host_protect and Landlock refuses unless accepted.
        std::fs::write(&token_file, "secret").unwrap();
        assert!(p.required().contains(&Cap::FsHostProtect));
        assert!(p.missing(Backend::WinAcl).contains(&Cap::FsHostProtect));
        let err = Prepared::from_policy(p.clone(), &ws).err().unwrap().to_string();
        assert!(err.contains("fs_host_protect"), "{err}");

        let mut accepted = p.clone();
        accepted.accept_partial.push(Cap::FsHostProtect);
        let prepared = Prepared::from_policy(accepted, &ws).unwrap();
        let lua = Lua::new();
        let report = prepared.report(&lua).unwrap();
        assert_eq!(report.get::<String>("enforcement").unwrap(), "partial");
        assert!(
            report
                .get::<mlua::Table>("unavailable")
                .unwrap()
                .sequence_values::<String>()
                .any(|v| v.unwrap() == "fs_host_protect")
        );
        let out_partial =
            spawn_landlock_wrapped(prepared.wrap("/bin/sh", &["-c".into(), "echo PARTIAL_OK".into()]), &ws);
        assert!(out_partial.status.success(), "landlock partial run failed: {out_partial:?}");
        assert!(String::from_utf8_lossy(&out_partial.stdout).contains("PARTIAL_OK"));

        // 5. W4(b): Read-allowlist policy whose writable root covers MARE_HOME must NOT be satisfied.
        let mut restricted_covering_home = make(&Lua::new(), &ws, &[]).unwrap();
        restricted_covering_home.restrict_read = true;
        let err_covered = Prepared::from_policy(restricted_covering_home, &ws).err().unwrap().to_string();
        assert!(err_covered.contains("fs_host_protect"), "writable root covering MARE_HOME must fail: {err_covered}");

        // 6. W4(b): Read-allowlist policy that does NOT touch MARE_HOME is satisfied without PARTIAL.
        let outside_ws = tempfile::tempdir().unwrap();
        let mut restricted = make(&Lua::new(), outside_ws.path(), &[]).unwrap().with_level(Level::ReadOnly).unwrap();
        restricted.restrict_read = true;
        let prep_read = Prepared::from_policy(restricted, outside_ws.path()).unwrap();
        assert_ne!(prep_read.report(&Lua::new()).unwrap().get::<String>("enforcement").unwrap(), "partial");
        let out_read = spawn_landlock_wrapped(
            prep_read.wrap("/bin/sh", &["-c".into(), "echo READMASK_OK".into()]),
            outside_ws.path(),
        );
        assert!(out_read.status.success(), "landlock readmask run failed: {out_read:?}");
        assert!(String::from_utf8_lossy(&out_read.stdout).contains("READMASK_OK"));
        println!("LANDLOCK_HOST_PROTECT_VERIFIED");
        std::process::exit(0);
    }

    let ws = tempfile::tempdir().unwrap();
    let mare_home = ws.path().join("mare-home");
    std::fs::create_dir_all(&mare_home).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ossandbox::s8_tests::fs_host_protect_gates_landlock_and_winacl_when_token_exists",
            "--nocapture",
        ])
        .env(CHILD, ws.path())
        .env("MARE_SANDBOX_BACKEND", "landlock")
        .env("MARE_HOME", &mare_home)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(42) {
        for line in stderr.lines().filter(|l| l.contains("SKIPPED:")) {
            eprintln!("{line}");
        }
        let require_landlock =
            crate::ossandbox::landlock_abi().is_some() || std::env::var_os("MARE_TEST_REQUIRE_LANDLOCK").is_some();
        assert!(!require_landlock, "Landlock is expected in this environment, but child skipped: {stderr}");
        return;
    }
    assert!(out.status.success(), "landlock child failed: {out:?}\nstderr:\n{stderr}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("LANDLOCK_HOST_PROTECT_VERIFIED"),
        "landlock child did not complete assertions:\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn raw_seatbelt_profile_never_satisfies_fs_host_protect() {
    const CHILD: &str = "MARE_TEST_RAW_SEATBELT_HOST_PROTECT";
    let Ok(ws_str) = std::env::var(CHILD) else {
        run_with_mare_home_subprocess(
            CHILD,
            "raw_seatbelt_profile_never_satisfies_fs_host_protect",
            "RAW_SEATBELT_VERIFIED",
        );
        return;
    };
    let ws = std::path::Path::new(&ws_str);

    let token_file = mare_shared::paths::host_token_file();
    mare_shared::private::create_dir_all(token_file.parent().unwrap()).unwrap();
    std::fs::write(&token_file, "secret").unwrap();

    let mut p = make(&Lua::new(), ws, &[]).unwrap();
    p.restrict_read = true;
    p.profile = Some("(version 1)(allow default)".into());
    assert!(p.missing(Backend::Seatbelt).contains(&Cap::FsHostProtect));

    #[cfg(target_os = "macos")]
    {
        if backend() == Backend::Seatbelt {
            let err = Prepared::from_policy(p.clone(), ws).err().unwrap().to_string();
            assert!(err.contains("fs_host_protect"), "{err}");
            p.accept_partial.push(Cap::FsHostProtect);
            let prep = Prepared::from_policy(p, ws).unwrap();
            assert_eq!(prep.report(&Lua::new()).unwrap().get::<String>("enforcement").unwrap(), "partial");
        } else {
            eprintln!(
                "SKIPPED: raw_seatbelt_profile_never_satisfies_fs_host_protect (backend is {})",
                backend().name()
            );
        }
    }
    println!("RAW_SEATBELT_VERIFIED");
}

#[cfg(windows)]
#[test]
fn winacl_default_tier_gates_fs_host_protect_and_spawns_restricted_command() {
    const CHILD: &str = "MARE_TEST_WINACL_HOST_PROTECT";
    let Ok(ws_str) = std::env::var(CHILD) else {
        if backend() != Backend::WinAcl {
            eprintln!(
                "SKIPPED: winacl_default_tier_gates_fs_host_protect_and_spawns_restricted_command (backend is {})",
                backend().name()
            );
            return;
        }
        run_with_mare_home_subprocess(
            CHILD,
            "winacl_default_tier_gates_fs_host_protect_and_spawns_restricted_command",
            "WINACL_HOST_PROTECT_VERIFIED",
        );
        return;
    };
    assert_eq!(backend(), Backend::WinAcl, "child must run under winacl backend");
    let ws = std::path::Path::new(&ws_str);

    let p = make(&Lua::new(), ws, &[]).unwrap().with_level(Level::ReadOnly).unwrap();
    let prep_absent = Prepared::from_policy(p.clone(), ws).unwrap();
    let denied_file = ws.join("winacl_denied.txt");
    let cmd_absent = format!("echo WINACL_ABSENT & echo x > \"{}\"", denied_file.display());
    let w_absent = prep_absent.wrap("cmd", &["/C".into(), cmd_absent]);
    let out_absent = std::process::Command::new(&w_absent.prog).args(&w_absent.args).output().unwrap();
    assert!(String::from_utf8_lossy(&out_absent.stdout).contains("WINACL_ABSENT"), "{out_absent:?}");
    assert!(!denied_file.exists(), "ReadOnly WinAcl must deny write to workspace");

    let rot_err = crate::http_serve::rotate_host_token_with_partial(false).unwrap_err();
    assert!(rot_err.contains("fs_host_protect"), "{rot_err}");
    let token_file = mare_shared::paths::host_token_file();
    assert!(!token_file.exists(), "producer refusal must not create token file");

    assert!(crate::http_serve::rotate_host_token_with_partial(true).is_ok());
    assert!(token_file.exists());

    let err = Prepared::from_policy(p.clone(), ws).err().unwrap().to_string();
    assert!(err.contains("fs_host_protect"), "{err}");

    let mut accepted = p;
    accepted.accept_partial.push(Cap::FsHostProtect);
    let prep_partial = Prepared::from_policy(accepted, ws).unwrap();
    assert_eq!(prep_partial.report(&Lua::new()).unwrap().get::<String>("enforcement").unwrap(), "partial");
    let w_partial = prep_partial.wrap("cmd", &["/C".into(), "echo WINACL_PARTIAL".into()]);
    let out_partial = std::process::Command::new(&w_partial.prog).args(&w_partial.args).output().unwrap();
    assert!(out_partial.status.success(), "{out_partial:?}");
    assert!(String::from_utf8_lossy(&out_partial.stdout).contains("WINACL_PARTIAL"), "{out_partial:?}");
    println!("WINACL_HOST_PROTECT_VERIFIED");
}

#[tokio::test]
async fn fs_walk_and_index_prune_host_token_dir_under_exec_ctx() {
    const CHILD: &str = "MARE_TEST_FS_WALK_PRUNE_HOST_TOKEN";
    let Ok(ws_str) = std::env::var(CHILD) else {
        run_with_mare_home_subprocess(
            CHILD,
            "fs_walk_and_index_prune_host_token_dir_under_exec_ctx",
            "FS_WALK_INDEX_PRUNE_VERIFIED",
        );
        return;
    };
    let ws = std::path::Path::new(&ws_str);

    let token_file = mare_shared::paths::host_token_file();
    let host_dir = token_file.parent().unwrap().to_path_buf();
    let state_dir = host_dir.parent().unwrap().to_path_buf();
    mare_shared::private::create_dir_all(&host_dir).unwrap();
    std::fs::write(&token_file, "secret-token").unwrap();
    std::fs::write(state_dir.join("visible.txt"), "ok").unwrap();

    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    lua.globals().set("mare", mare.clone()).unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::fs::install(&lua, &mare, ws.to_path_buf()).unwrap();

    let res: (Vec<String>, bool, Vec<String>) = lua
        .load(
            r#"
            local state_dir, host_dir = ...
            local walked, indexed
            local direct_ok = true
            local ctx = {
                tool = "test_walk",
                cwd = state_dir,
                sandbox = { level = "read-only" },
            }
            mare.exec.run(ctx, function()
                walked = mare.fs.walk(state_dir, { hidden = true, gitignore = false })
                local ok = pcall(mare.fs.walk, host_dir, { hidden = true, gitignore = false })
                direct_ok = ok
                local idx = mare.fs.index(state_dir, { hidden = true, gitignore = false })
                idx:refresh({ min_interval_ms = 0 })
                indexed = idx:files()
            end)
            return walked, direct_ok, indexed
            "#,
        )
        .call_async((state_dir.to_string_lossy().into_owned(), host_dir.to_string_lossy().into_owned()))
        .await
        .unwrap();

    let (walked, direct_ok, indexed) = res;
    assert!(walked.iter().any(|p| p == "visible.txt"), "ancestor walk must include visible.txt: {walked:?}");
    assert!(!walked.iter().any(|p| p.contains("host") || p.contains("token")), "walk leaked host dir: {walked:?}");
    assert!(!direct_ok, "walking host_dir directly must be refused");
    assert!(indexed.iter().any(|p| p == "visible.txt"), "index must include visible.txt: {indexed:?}");
    assert!(!indexed.iter().any(|p| p.contains("host") || p.contains("token")), "index leaked host dir: {indexed:?}");
    println!("FS_WALK_INDEX_PRUNE_VERIFIED");
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_blocks_parent_dir_rename_and_symlink_escape() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    const CHILD: &str = "MARE_TEST_BWRAP_PARENT_ESCAPE";
    let Ok(ws_str) = std::env::var(CHILD) else {
        if !require_bwrap_or_skip("bwrap_blocks_parent_dir_rename_and_symlink_escape") {
            return;
        }
        run_with_mare_home_subprocess(
            CHILD,
            "bwrap_blocks_parent_dir_rename_and_symlink_escape",
            "PARENT_ESCAPE_VERIFIED",
        );
        return;
    };
    assert_eq!(backend(), Backend::Bwrap, "child must run under bwrap backend");
    let ws = std::path::Path::new(&ws_str);
    let mare_home = std::path::PathBuf::from(std::env::var("MARE_HOME").unwrap());
    let state_dir = mare_home.join("state");
    let evil_dir = ws.join("evil");
    std::fs::create_dir_all(evil_dir.join("host")).unwrap();

    // 1. Real process barrier test: token does not exist yet when bwrap starts.
    // Child attempts to rename `state` or `mare_home` and replace with symlink to `evil`,
    // then waits for parent to create token, and tries to read it.
    let p = make(&Lua::new(), ws, &[]).unwrap();
    let prep = Prepared::from_policy(p.clone(), ws).unwrap();
    let token_file = mare_shared::paths::host_token_file();
    let script = format!(
        "set +e; \
         mv \"{state}\" \"{state}.old\" 2>/dev/null && ln -s \"{evil}\" \"{state}\"; \
         mv \"{mh}\" \"{mh}.old\" 2>/dev/null && ln -s \"{evil}\" \"{mh}\"; \
         echo READY; \
         read _go; \
         test ! -r \"{tok}\" && test ! -r \"{evil}/host/token\" && echo BLOCKED",
        state = state_dir.display(),
        mh = mare_home.display(),
        evil = evil_dir.display(),
        tok = token_file.display(),
    );
    let w = prep.wrap("/bin/sh", &["-c".into(), script]);
    let mut child = Command::new(&w.prog)
        .args(&w.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "READY", "bwrap child did not reach READY barrier");

    // Parent creates the token after child tried to redirect parent dirs.
    let tok = crate::http_serve::ensure_host_token_at(&token_file).unwrap();
    assert_eq!(tok.len(), 43);

    writeln!(child.stdin.as_mut().unwrap(), "go").unwrap();
    let mut rest = String::new();
    stdout.read_line(&mut rest).unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "bwrap child failed (parent rename/symlink escape succeeded?): {status:?}");
    assert_eq!(rest.trim(), "BLOCKED");

    // 2. Symlinked ancestor inside writable root cannot be locked -> refused unless accept_partial.
    let link_home = ws.join("symlink-home");
    std::os::unix::fs::symlink(ws.join("real-target"), &link_home).unwrap();
    std::fs::create_dir_all(ws.join("real-target")).unwrap();
    let orig_home = std::env::var_os("MARE_HOME").unwrap();
    // SAFETY: single-threaded test subprocess, no concurrent env readers.
    unsafe { std::env::set_var("MARE_HOME", &link_home) };
    let err = Prepared::from_policy(p.clone(), ws).err().unwrap().to_string();
    assert!(err.contains("fs_host_protect"), "symlinked MARE_HOME ancestor must be refused: {err}");
    unsafe { std::env::set_var("MARE_HOME", orig_home) };
    println!("PARENT_ESCAPE_VERIFIED");
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_treats_dev_shm_unmaskable_path_as_gap_even_before_token_created() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    const CHILD: &str = "MARE_TEST_BWRAP_DEV_SHM_GAP";
    if let Ok(ws_str) = std::env::var(CHILD) {
        assert_eq!(backend(), Backend::Bwrap, "child must run under bwrap backend");
        let ws = std::path::Path::new(&ws_str);
        let token_file = mare_shared::paths::host_token_file();
        let p = make(&Lua::new(), ws, &[]).unwrap();

        // Token is absent, yet path under /dev/shm cannot be masked -> both producer_gate and Prepared refuse.
        let gate_err = super::protected::producer_gate(false).unwrap_err();
        assert!(gate_err.contains("fs_host_protect"), "{gate_err}");
        let prep_err = Prepared::from_policy(p.clone(), ws).err().unwrap().to_string();
        assert!(prep_err.contains("fs_host_protect"), "{prep_err}");

        // With explicit accept_partial, Prepared reports PARTIAL and producer_gate(true) succeeds.
        let mut accepted = p;
        accepted.accept_partial.push(Cap::FsHostProtect);
        let prep = Prepared::from_policy(accepted, ws).unwrap();
        assert_eq!(prep.report(&Lua::new()).unwrap().get::<String>("enforcement").unwrap(), "partial");
        assert!(super::protected::producer_gate(true).is_ok());

        // Start bwrap before token exists, create token after start -> confirms /dev/shm is exposed!
        let script = format!("echo READY; read _go; cat \"{}\"", token_file.display());
        let w = prep.wrap("/bin/sh", &["-c".into(), script]);
        let mut child =
            Command::new(&w.prog).args(&w.args).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "READY");
        let tok = crate::http_serve::ensure_host_token_at(&token_file).unwrap();
        writeln!(child.stdin.as_mut().unwrap(), "go").unwrap();
        let mut read_tok = String::new();
        stdout.read_line(&mut read_tok).unwrap();
        let status = child.wait().unwrap();
        assert!(status.success());
        assert_eq!(read_tok.trim(), tok);
        println!("DEV_SHM_GAP_VERIFIED");
        return;
    }

    if !require_bwrap_or_skip("bwrap_treats_dev_shm_unmaskable_path_as_gap_even_before_token_created") {
        return;
    }
    let Ok(shm_ws) = tempfile::tempdir_in("/dev/shm") else {
        eprintln!("SKIPPED: /dev/shm not writable");
        return;
    };
    let mare_home = shm_ws.path().join("mare-home");
    std::fs::create_dir_all(&mare_home).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ossandbox::s8_tests::bwrap_treats_dev_shm_unmaskable_path_as_gap_even_before_token_created",
            "--nocapture",
        ])
        .env(CHILD, shm_ws.path())
        .env("MARE_HOME", &mare_home)
        .output()
        .unwrap();
    assert!(out.status.success(), "dev/shm child failed: {out:?}\nstderr:\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("DEV_SHM_GAP_VERIFIED"),
        "dev/shm child did not complete assertions:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_recognizes_ancestor_deny_read_mask_without_relaxing_protection() {
    const CHILD: &str = "MARE_TEST_BWRAP_ANCESTOR_DENY_READ";
    let Ok(ws_str) = std::env::var(CHILD) else {
        if !require_bwrap_or_skip("bwrap_recognizes_ancestor_deny_read_mask_without_relaxing_protection") {
            return;
        }
        run_with_mare_home_subprocess(
            CHILD,
            "bwrap_recognizes_ancestor_deny_read_mask_without_relaxing_protection",
            "ANCESTOR_DENY_READ_VERIFIED",
        );
        return;
    };
    assert_eq!(backend(), Backend::Bwrap, "child must run under bwrap backend");
    let ws = std::path::Path::new(&ws_str);
    let token_file = mare_shared::paths::host_token_file();
    let state_dir = token_file.parent().unwrap().parent().unwrap().to_path_buf();
    let mare_home = state_dir.parent().unwrap().to_path_buf();
    let tok = crate::http_serve::ensure_host_token_at(&token_file).unwrap();
    std::fs::write(state_dir.join("sibling-secret"), "hidden").unwrap();
    std::fs::write(ws.join("control.txt"), "visible").unwrap();

    // `deny_read` masks `state_dir` (ancestor of `host_token_dir`). Accept only `fs_deny_read`,
    // NOT `fs_host_protect` — Prepared must recognize the ancestor mask satisfies `fs_host_protect`.
    let lua = Lua::new();
    let mut p = make(&lua, ws, &[state_dir.to_str().unwrap()]).unwrap();
    p.accept_partial.push(Cap::FsDenyRead);
    let prep = Prepared::from_policy(p, ws).unwrap();
    let report = prep.report(&lua).unwrap();
    let unavailable: Vec<String> =
        report.get::<mlua::Table>("unavailable").unwrap().sequence_values::<String>().map(|v| v.unwrap()).collect();
    assert!(
        !unavailable.iter().any(|c| c == "fs_host_protect"),
        "ancestor deny_read mask must satisfy fs_host_protect, got unavailable={unavailable:?}"
    );

    // Positive & negative controls inside real bwrap child:
    // - control.txt is readable
    // - token_file and sibling-secret are unreadable
    // - parent `mare_home` cannot be renamed/redirected
    let script = format!(
        "test \"$(cat '{ctrl}')\" = visible && test ! -r '{tokf}' && test ! -r '{sib}' && ! mv '{mh}' '{mh}.old' 2>/dev/null",
        ctrl = ws.join("control.txt").display(),
        tokf = token_file.display(),
        sib = state_dir.join("sibling-secret").display(),
        mh = mare_home.display(),
    );
    let w = prep.wrap("/bin/sh", &["-c".into(), script]);
    let out = std::process::Command::new(&w.prog).args(&w.args).output().unwrap();
    assert!(out.status.success(), "bwrap ancestor deny_read check failed: {out:?}");
    assert_eq!(std::fs::read_to_string(&token_file).unwrap(), tok);
    println!("ANCESTOR_DENY_READ_VERIFIED");
}

#[test]
fn strict_list_on_ancestor_of_host_token_dir_trims_protected_subtree() {
    const CHILD: &str = "MARE_TEST_STRICT_LIST_ANCESTOR";
    let Ok(ws_str) = std::env::var(CHILD) else {
        run_with_mare_home_subprocess(
            CHILD,
            "strict_list_on_ancestor_of_host_token_dir_trims_protected_subtree",
            "STRICT_LIST_ANCESTOR_VERIFIED",
        );
        return;
    };
    let ws = std::path::Path::new(&ws_str);
    let token_file = mare_shared::paths::host_token_file();
    let host_dir = token_file.parent().unwrap().to_path_buf();
    let state_dir = host_dir.parent().unwrap().to_path_buf();
    mare_shared::private::create_dir_all(&host_dir).unwrap();
    std::fs::write(&token_file, "secret").unwrap();
    std::fs::write(state_dir.join("visible.txt"), "ok").unwrap();

    let p = make(&Lua::new(), ws, &[]).unwrap();
    let entries = crate::fs::list_dir_entries(&state_dir, Some(&p), true).unwrap();
    assert!(entries.iter().any(|(name, _)| name == "visible.txt"), "expected visible.txt in {entries:?}");
    assert!(!entries.iter().any(|(name, _)| name == "host"), "protected host dir must be trimmed: {entries:?}");

    let direct_err = crate::fs::list_dir_entries(&host_dir, Some(&p), true).unwrap_err();
    assert_eq!(direct_err.kind(), std::io::ErrorKind::PermissionDenied);
    println!("STRICT_LIST_ANCESTOR_VERIFIED");
}

#[test]
fn windows_enhanced_w4b_not_applied_and_no_defaults_keeps_host_protect() {
    let ws = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut p = make(&Lua::new(), ws.path(), &[]).unwrap().with_level(Level::ReadOnly).unwrap();
    p.restrict_read = true;
    // W4(b) read-allowlist inference must NOT satisfy `fs_host_protect` on Backend::WinUser
    // when `host_protect_covered()` is false (enhanced_win adds grants rather than excluding).
    if !crate::winsandbox_user::host_protect_covered() {
        assert!(!p.host_protect_satisfied(Backend::WinUser, &[], false));
    }
    let defaults = crate::winsandbox_user::default_deny_read(home.path(), None, None);
    assert!(
        !defaults.iter().any(|d| d.to_string_lossy().replace('\\', "/").ends_with(".local/state/mare/host")),
        "default_deny_read must not hardcode .local/state/mare/host"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_blocks_relative_mare_home_parent_rename_and_refuses_relative_symlink() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    const CHILD: &str = "MARE_TEST_BWRAP_RELATIVE_MARE_HOME";
    if let Ok(ws_str) = std::env::var(CHILD) {
        // the child never skips: the parent already probed bwrap and requires it here
        assert_eq!(backend(), Backend::Bwrap, "relative MARE_HOME child needs bwrap");
        let ws = std::path::Path::new(&ws_str);
        std::env::set_current_dir(ws).unwrap();

        // 1. Relative symlink `MARE_HOME=link-home` inside writable root must be refused.
        std::fs::create_dir_all(ws.join("real-target")).unwrap();
        std::os::unix::fs::symlink("real-target", ws.join("link-home")).unwrap();
        // SAFETY: single-threaded test subprocess, no concurrent env readers.
        unsafe { std::env::set_var("MARE_HOME", "link-home") };
        let p = make(&Lua::new(), ws, &[]).unwrap();
        let err = Prepared::from_policy(p.clone(), ws).err().unwrap().to_string();
        assert!(err.contains("fs_host_protect"), "relative symlink MARE_HOME must be refused: {err}");

        // 2. Relative real dir `MARE_HOME=rel-home` inside writable root:
        //    real bwrap child barrier test before token exists.
        std::fs::create_dir_all(ws.join("rel-home")).unwrap();
        // SAFETY: single-threaded test subprocess, no concurrent env readers.
        unsafe { std::env::set_var("MARE_HOME", "rel-home") };
        let prep = Prepared::from_policy(p, ws).unwrap();
        let evil_dir = ws.join("evil");
        std::fs::create_dir_all(evil_dir.join("host")).unwrap();
        let token_file = ws.join("rel-home/state/host/token");
        let script = format!(
            "set +e; \
             mv \"{ws}/rel-home/state\" \"{ws}/rel-home/state.old\" 2>/dev/null && ln -s \"{evil}\" \"{ws}/rel-home/state\"; \
             mv \"{ws}/rel-home\" \"{ws}/rel-home.old\" 2>/dev/null && ln -s \"{evil}\" \"{ws}/rel-home\"; \
             echo READY; \
             read _go; \
             test ! -r \"{tok}\" && test ! -r \"{evil}/host/token\" && echo BLOCKED",
            ws = ws.display(),
            evil = evil_dir.display(),
            tok = token_file.display(),
        );
        let w = prep.wrap("/bin/sh", &["-c".into(), script]);
        let mut child = Command::new(&w.prog)
            .args(&w.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "READY", "bwrap child did not reach READY barrier");

        let tok = crate::http_serve::ensure_host_token_at(&token_file).unwrap();
        assert_eq!(tok.len(), 43);

        writeln!(child.stdin.as_mut().unwrap(), "go").unwrap();
        let mut rest = String::new();
        stdout.read_line(&mut rest).unwrap();
        let status = child.wait().unwrap();
        assert!(status.success(), "bwrap relative MARE_HOME barrier failed: {status:?}");
        assert_eq!(rest.trim(), "BLOCKED");
        // printed only after every assertion above held; the parent requires it
        println!("RELATIVE_MARE_HOME_VERIFIED");
        return;
    }

    if !require_bwrap_or_skip("bwrap_blocks_relative_mare_home_parent_rename_and_refuses_relative_symlink") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let ws = dunce::canonicalize(tmp.path()).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ossandbox::s8_tests::bwrap_blocks_relative_mare_home_parent_rename_and_refuses_relative_symlink",
            "--nocapture",
        ])
        .env(CHILD, &ws)
        .env("MARE_TEST_REQUIRE_BWRAP", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "relative MARE_HOME subprocess failed: {out:?}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("RELATIVE_MARE_HOME_VERIFIED"),
        "the child did not complete its assertions:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_masks_and_locks_bind_mount_aliases_of_host_protected() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    const CHILD: &str = "MARE_TEST_BWRAP_BIND_ALIAS_HOST_PROTECT";
    if let Ok(base_str) = std::env::var(CHILD) {
        assert_eq!(backend(), Backend::Bwrap, "bind-alias child must run under bwrap backend");
        let base = std::path::Path::new(&base_str);
        let srv_app = base.join("srv-app");
        let work_alias = base.join("work-alias");
        let evil_dir = work_alias.join("evil");
        std::fs::create_dir_all(&srv_app).unwrap();
        std::fs::create_dir_all(&work_alias).unwrap();

        assert!(
            Command::new("mount").arg("--bind").arg(&srv_app).arg(&work_alias).status().unwrap().success(),
            "mount --bind failed"
        );
        std::fs::create_dir_all(evil_dir.join("host")).unwrap();
        // SAFETY: single-threaded test subprocess, no concurrent env readers.
        unsafe { std::env::set_var("MARE_HOME", &srv_app) };

        let p = make(&Lua::new(), &work_alias, &[]).unwrap();
        let prep = Prepared::from_policy(p, &work_alias).unwrap();

        // Real bwrap child: verify evil_dir is visible/writable inside sandbox, assert parent
        // directory rename fails, and verify token is masked via both original and alias paths
        // after token creation.
        let orig_token = srv_app.join("state/host/token");
        let alias_token = work_alias.join("state/host/token");
        let script = format!(
            "set -e; \
             test -d \"{evil}\" && touch \"{evil}/probe\"; \
             if mv \"{work}/state\" \"{work}/state.old\" 2>/dev/null; then \
                 echo RENAME_SUCCEEDED; \
                 exit 1; \
             fi; \
             echo RENAME_BLOCKED; \
             echo READY; \
             read _go; \
             test ! -r \"{orig}\" && test ! -r \"{alias}\" && test ! -r \"{evil}/host/token\" && echo BLOCKED",
            work = work_alias.display(),
            evil = evil_dir.display(),
            orig = orig_token.display(),
            alias = alias_token.display(),
        );
        let w = prep.wrap("/bin/sh", &["-c".into(), script]);
        let mut child = Command::new(&w.prog)
            .args(&w.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut rename_line = String::new();
        stdout.read_line(&mut rename_line).unwrap();
        assert_eq!(rename_line.trim(), "RENAME_BLOCKED", "alias parent dir rename must fail");
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "READY", "bwrap bind-alias child did not reach READY barrier");

        let tok = crate::http_serve::ensure_host_token_at(&orig_token).unwrap();
        assert_eq!(tok.len(), 43);

        writeln!(child.stdin.as_mut().unwrap(), "go").unwrap();
        let mut rest = String::new();
        stdout.read_line(&mut rest).unwrap();
        let status = child.wait().unwrap();
        assert!(status.success(), "bwrap bind-alias child escaped: {status:?}");
        assert_eq!(rest.trim(), "BLOCKED");
        println!("BIND_ALIAS_VERIFIED");
        return;
    }

    if !require_bwrap_or_skip("bwrap_masks_and_locks_bind_mount_aliases_of_host_protected") {
        return;
    }
    if !require_unshare_or_skip(
        "bwrap_masks_and_locks_bind_mount_aliases_of_host_protected",
        &["--user", "--map-root-user", "--mount"],
    ) {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let base = dunce::canonicalize(tmp.path()).unwrap();
    let out = Command::new("unshare")
        .args(["--user", "--map-root-user", "--mount"])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ossandbox::s8_tests::bwrap_masks_and_locks_bind_mount_aliases_of_host_protected",
            "--nocapture",
        ])
        .env(CHILD, &base)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "bind-alias subprocess failed: {out:?}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("BIND_ALIAS_VERIFIED"),
        "bind-alias subprocess did not complete assertions:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_refuses_relative_symlink_dotdot_mare_home_before_token() {
    const CHILD: &str = "MARE_TEST_BWRAP_SYMLINK_DOTDOT_MARE_HOME";
    if let Ok(ws_str) = std::env::var(CHILD) {
        assert_eq!(backend(), Backend::Bwrap, "child must run under bwrap backend");
        let ws = std::path::Path::new(&ws_str);
        std::env::set_current_dir(ws).unwrap();

        std::fs::create_dir_all(ws.join("safe/sub")).unwrap();
        std::fs::create_dir_all(ws.join("safe/app")).unwrap();
        std::os::unix::fs::symlink(ws.join("safe/sub"), ws.join("link")).unwrap();
        // SAFETY: single-threaded test subprocess, no concurrent env readers.
        unsafe { std::env::set_var("MARE_HOME", "link/../app") };

        let p = make(&Lua::new(), ws, &[]).unwrap();
        let err = Prepared::from_policy(p, ws)
            .err()
            .expect("relative MARE_HOME=link/../app crossing symlink inside writable root must be refused")
            .to_string();
        assert!(err.contains("fs_host_protect"), "expected fs_host_protect refusal, got: {err}");
        println!("DOTDOT_SYMLINK_REFUSED");
        return;
    }

    if !require_bwrap_or_skip("bwrap_refuses_relative_symlink_dotdot_mare_home_before_token") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let ws = dunce::canonicalize(tmp.path()).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ossandbox::s8_tests::bwrap_refuses_relative_symlink_dotdot_mare_home_before_token",
            "--nocapture",
        ])
        .env(CHILD, &ws)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "dotdot symlink MARE_HOME subprocess failed: {out:?}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("DOTDOT_SYMLINK_REFUSED"),
        "child did not complete assertions:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_refuses_restrict_read_when_mount_inspection_fails_with_alias() {
    use std::process::Command;

    const CHILD: &str = "MARE_TEST_BWRAP_MOUNT_FAIL_RESTRICT_READ_ALIAS";
    if let Ok(base_str) = std::env::var(CHILD) {
        assert_eq!(backend(), Backend::Bwrap, "child must run under bwrap backend");
        let base = std::path::Path::new(&base_str);
        let srv_app = base.join("srv-app");
        let work_alias = base.join("work-alias");
        std::fs::create_dir_all(&srv_app).unwrap();
        std::fs::create_dir_all(&work_alias).unwrap();

        assert!(
            Command::new("mount").arg("--bind").arg(&srv_app).arg(&work_alias).status().unwrap().success(),
            "mount --bind failed"
        );
        let token_path = srv_app.join("state/host/token");
        crate::http_serve::ensure_host_token_at(&token_path).unwrap();

        // SAFETY: single-threaded test subprocess, no concurrent env readers.
        unsafe { std::env::set_var("MARE_HOME", &srv_app) };

        // ReadOnly + restrict_read = true with readable = [work_alias] while /proc NSpid mismatches
        // (mount_inspection::protection_aliases fails): W4(b) must NOT fall back to lexical prefix!
        let mut p = make(&Lua::new(), &work_alias, &[]).unwrap().with_level(Level::ReadOnly).unwrap();
        p.restrict_read = true;
        p.readable = vec![work_alias.clone()];
        assert!(
            p.missing(Backend::Bwrap).contains(&Cap::FsHostProtect),
            "Policy::missing must report FsHostProtect when mount inspection fails"
        );
        let err = Prepared::from_policy(p, &work_alias)
            .err()
            .expect("Prepared::from_policy must refuse restrict_read when mount inspection fails")
            .to_string();
        assert!(err.contains("fs_host_protect"), "expected fs_host_protect refusal, got: {err}");
        println!("MOUNT_FAIL_RESTRICT_READ_REFUSED");
        return;
    }

    if !require_bwrap_or_skip("bwrap_refuses_restrict_read_when_mount_inspection_fails_with_alias") {
        return;
    }
    if !require_unshare_or_skip(
        "bwrap_refuses_restrict_read_when_mount_inspection_fails_with_alias",
        &["--user", "--map-root-user", "--mount", "--pid", "--fork"],
    ) {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let base = dunce::canonicalize(tmp.path()).unwrap();
    let out = Command::new("unshare")
        .args(["--user", "--map-root-user", "--mount", "--pid", "--fork"])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ossandbox::s8_tests::bwrap_refuses_restrict_read_when_mount_inspection_fails_with_alias",
            "--nocapture",
        ])
        .env(CHILD, &base)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "mount-fail restrict_read subprocess failed: {out:?}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("MOUNT_FAIL_RESTRICT_READ_REFUSED"),
        "child did not complete assertions:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_capability_skip_is_explicit_and_enforced_when_required() {
    use std::process::Command;

    let exe = std::env::current_exe().unwrap();

    // 1. When MARE_TEST_REQUIRE_BWRAP=1 and bwrap backend is unavailable, test must fail (not silent pass).
    let out_req_bwrap = Command::new(&exe)
        .args([
            "--exact",
            "ossandbox::s8_tests::bwrap_refuses_relative_symlink_dotdot_mare_home_before_token",
            "--nocapture",
        ])
        .env("MARE_SANDBOX_BACKEND", "none")
        .env("MARE_TEST_REQUIRE_BWRAP", "1")
        .output()
        .unwrap();
    assert!(
        !out_req_bwrap.status.success(),
        "bwrap test silently passed despite MARE_TEST_REQUIRE_BWRAP=1 and MARE_SANDBOX_BACKEND=none"
    );
    let stderr_req_bwrap = String::from_utf8_lossy(&out_req_bwrap.stderr);
    assert!(
        stderr_req_bwrap.contains("MARE_TEST_REQUIRE_BWRAP"),
        "expected MARE_TEST_REQUIRE_BWRAP failure message, got stderr:\n{stderr_req_bwrap}"
    );

    // 2. When MARE_TEST_REQUIRE_BWRAP is unset and bwrap is unavailable, skip must be explicitly marked.
    let out_skip_bwrap = Command::new(&exe)
        .args([
            "--exact",
            "ossandbox::s8_tests::bwrap_refuses_relative_symlink_dotdot_mare_home_before_token",
            "--nocapture",
        ])
        .env("MARE_SANDBOX_BACKEND", "none")
        .env_remove("MARE_TEST_REQUIRE_BWRAP")
        .output()
        .unwrap();
    assert!(out_skip_bwrap.status.success(), "bwrap skip path failed unexpectedly: {out_skip_bwrap:?}");
    let stderr_skip_bwrap = String::from_utf8_lossy(&out_skip_bwrap.stderr);
    assert!(
        stderr_skip_bwrap
            .contains("SKIPPED[capability=bwrap]: bwrap_refuses_relative_symlink_dotdot_mare_home_before_token"),
        "expected explicit SKIPPED[capability=bwrap] marker, got stderr:\n{stderr_skip_bwrap}"
    );

    // 3. When bwrap works but unshare is unavailable, MARE_TEST_REQUIRE_UNSHARE=1 must fail and unset must mark skip.
    if backend() == Backend::Bwrap {
        let find_bin = |name: &str| {
            std::env::var_os("PATH")
                .and_then(|p| std::env::split_paths(&p).map(|dir| dir.join(name)).find(|cand| cand.is_file()))
                .unwrap_or_else(|| panic!("{name} binary must exist in PATH when backend() == Backend::Bwrap"))
        };
        let fake_bin = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(find_bin("bwrap"), fake_bin.path().join("bwrap")).unwrap();
        std::os::unix::fs::symlink(find_bin("true"), fake_bin.path().join("true")).unwrap();

        let out_req_unshare = Command::new(&exe)
            .args([
                "--exact",
                "ossandbox::s8_tests::bwrap_refuses_restrict_read_when_mount_inspection_fails_with_alias",
                "--nocapture",
            ])
            .env("PATH", fake_bin.path())
            .env("MARE_TEST_REQUIRE_UNSHARE", "1")
            .env_remove("MARE_TEST_REQUIRE_BWRAP")
            .output()
            .unwrap();
        assert!(
            !out_req_unshare.status.success(),
            "unshare test silently passed despite MARE_TEST_REQUIRE_UNSHARE=1 and missing unshare"
        );
        let stderr_req_unshare = String::from_utf8_lossy(&out_req_unshare.stderr);
        assert!(
            stderr_req_unshare.contains("MARE_TEST_REQUIRE_UNSHARE"),
            "expected MARE_TEST_REQUIRE_UNSHARE failure message, got stderr:\n{stderr_req_unshare}"
        );

        let out_skip_unshare = Command::new(&exe)
            .args([
                "--exact",
                "ossandbox::s8_tests::bwrap_refuses_restrict_read_when_mount_inspection_fails_with_alias",
                "--nocapture",
            ])
            .env("PATH", fake_bin.path())
            .env_remove("MARE_TEST_REQUIRE_UNSHARE")
            .env_remove("MARE_TEST_REQUIRE_BWRAP")
            .output()
            .unwrap();
        assert!(out_skip_unshare.status.success(), "unshare skip path failed unexpectedly: {out_skip_unshare:?}");
        let stderr_skip_unshare = String::from_utf8_lossy(&out_skip_unshare.stderr);
        assert!(
            stderr_skip_unshare.contains(
                "SKIPPED[capability=unshare]: bwrap_refuses_restrict_read_when_mount_inspection_fails_with_alias"
            ),
            "expected explicit SKIPPED[capability=unshare] marker, got stderr:\n{stderr_skip_unshare}"
        );
    }

    // 4. Child-branch of subprocess security tests must fail (not silently skip) when backend is unavailable.
    let child_ws = tempfile::tempdir().unwrap();
    let child_home = child_ws.path().join("mare-home");
    std::fs::create_dir_all(&child_home).unwrap();
    let out_child_no_bwrap = Command::new(&exe)
        .args([
            "--exact",
            "ossandbox::s8_tests::bwrap_masks_host_token_dir_even_when_token_created_after_start",
            "--nocapture",
        ])
        .env("MARE_TEST_BWRAP_CREATED_AFTER_START", child_ws.path())
        .env("MARE_HOME", &child_home)
        .env("MARE_SANDBOX_BACKEND", "none")
        .env_remove("MARE_TEST_REQUIRE_BWRAP")
        .output()
        .unwrap();
    assert!(
        !out_child_no_bwrap.status.success(),
        "subprocess child branch must fail instead of silently skipping when backend is unavailable"
    );
}
