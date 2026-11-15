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
#[test]
fn strict_spawn_refuses_and_explicit_partial_is_reported() {
    if backend() != Backend::Bwrap {
        eprintln!("SKIPPED: strict_spawn_refuses_and_explicit_partial_is_reported (backend is {})", backend().name());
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
#[test]
fn bwrap_masks_files_and_directories_after_all_binds() {
    if backend() != Backend::Bwrap {
        eprintln!("SKIPPED: bwrap_masks_files_and_directories_after_all_binds (backend is {})", backend().name());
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

fn run_with_mare_home_subprocess(env_key: &str, test_name: &str) {
    let ws = tempfile::tempdir().unwrap();
    let mare_home = ws.path().join("mare-home");
    std::fs::create_dir_all(&mare_home).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("ossandbox::s8_tests::{test_name}")])
        .env(env_key, ws.path())
        .env("MARE_HOME", &mare_home)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{test_name} child failed: status={:?}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_masks_host_token_dir_even_when_token_created_after_start() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    if backend() != Backend::Bwrap {
        eprintln!(
            "SKIPPED: bwrap_masks_host_token_dir_even_when_token_created_after_start (backend is {})",
            backend().name()
        );
        return;
    }
    const CHILD: &str = "MARE_TEST_BWRAP_CREATED_AFTER_START";
    let Ok(ws_str) = std::env::var(CHILD) else {
        run_with_mare_home_subprocess(CHILD, "bwrap_masks_host_token_dir_even_when_token_created_after_start");
        return;
    };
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
}

#[test]
fn host_token_ancestors_are_readable_while_token_dir_and_files_are_unreadable() {
    const CHILD: &str = "MARE_TEST_HOST_TOKEN_ANCESTORS";
    let Ok(ws_str) = std::env::var(CHILD) else {
        run_with_mare_home_subprocess(
            CHILD,
            "host_token_ancestors_are_readable_while_token_dir_and_files_are_unreadable",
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
    if backend() != Backend::Bwrap {
        eprintln!(
            "SKIPPED: bwrap_masks_preexisting_host_token_and_temp_while_control_readable (backend is {})",
            backend().name()
        );
        return;
    }
    const CHILD: &str = "MARE_TEST_BWRAP_PREEXISTING";
    let Ok(ws_str) = std::env::var(CHILD) else {
        run_with_mare_home_subprocess(CHILD, "bwrap_masks_preexisting_host_token_and_temp_while_control_readable");
        return;
    };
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
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_refuses_when_protected_host_dir_creation_fails() {
    use std::os::unix::fs::PermissionsExt;
    if backend() != Backend::Bwrap {
        eprintln!("SKIPPED: bwrap_refuses_when_protected_host_dir_creation_fails (backend is {})", backend().name());
        return;
    }
    const CHILD: &str = "MARE_TEST_BWRAP_DIR_CREATION_FAILS";
    let Ok(ws_str) = std::env::var(CHILD) else {
        run_with_mare_home_subprocess(CHILD, "bwrap_refuses_when_protected_host_dir_creation_fails");
        return;
    };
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
            std::process::exit(0);
        }
        assert!(matches!(backend(), Backend::Landlock { .. }));
        assert!(!backend().caps().contains(&Cap::FsHostProtect));

        // 1. Token absent -> policy does not require fs_host_protect, real restricted command runs.
        assert_eq!(
            super::protected::secret_status(&super::protected::host_protected()[0]),
            super::protected::SecretStatus::Absent
        );
        assert!(!p.required().contains(&Cap::FsHostProtect));
        let prep_absent = Prepared::from_policy(p.clone(), &ws).unwrap();
        assert_ne!(prep_absent.report(&Lua::new()).unwrap().get::<String>("enforcement").unwrap(), "partial");
        let out_absent =
            spawn_landlock_wrapped(prep_absent.wrap("/bin/sh", &["-c".into(), "echo ABSENT_OK".into()]), &ws);
        assert!(out_absent.status.success(), "landlock absent run failed: {out_absent:?}");
        assert!(String::from_utf8_lossy(&out_absent.stdout).contains("ABSENT_OK"));

        // 2. Producer gate refuses creating token without explicit accept_partial, writing NO files.
        let err = super::protected::producer_gate(false).unwrap_err();
        assert!(err.contains("fs_host_protect"), "{err}");
        assert!(!host_dir.exists(), "producer_gate refusal must not create host dir");
        assert!(super::protected::producer_gate(true).is_ok());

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
        std::process::exit(0);
    }

    let ws = tempfile::tempdir().unwrap();
    let mare_home = ws.path().join("mare-home");
    std::fs::create_dir_all(&mare_home).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "ossandbox::s8_tests::fs_host_protect_gates_landlock_and_winacl_when_token_exists"])
        .env(CHILD, ws.path())
        .env("MARE_SANDBOX_BACKEND", "landlock")
        .env("MARE_HOME", &mare_home)
        .output()
        .unwrap();
    assert!(out.status.success(), "landlock child failed: {out:?}");
}

#[test]
fn raw_seatbelt_profile_never_satisfies_fs_host_protect() {
    const CHILD: &str = "MARE_TEST_RAW_SEATBELT_HOST_PROTECT";
    let Ok(ws_str) = std::env::var(CHILD) else {
        run_with_mare_home_subprocess(CHILD, "raw_seatbelt_profile_never_satisfies_fs_host_protect");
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
}

#[cfg(windows)]
#[test]
fn winacl_default_tier_gates_fs_host_protect_and_spawns_restricted_command() {
    if backend() != Backend::WinAcl {
        eprintln!(
            "SKIPPED: winacl_default_tier_gates_fs_host_protect_and_spawns_restricted_command (backend is {})",
            backend().name()
        );
        return;
    }
    const CHILD: &str = "MARE_TEST_WINACL_HOST_PROTECT";
    let Ok(ws_str) = std::env::var(CHILD) else {
        run_with_mare_home_subprocess(CHILD, "winacl_default_tier_gates_fs_host_protect_and_spawns_restricted_command");
        return;
    };
    let ws = std::path::Path::new(&ws_str);

    let p = make(&Lua::new(), ws, &[]).unwrap().with_level(Level::ReadOnly).unwrap();
    let prep_absent = Prepared::from_policy(p.clone(), ws).unwrap();
    let w_absent = prep_absent.wrap("cmd", &["/C".into(), "echo WINACL_ABSENT".into()]);
    let out_absent = std::process::Command::new(&w_absent.prog).args(&w_absent.args).output().unwrap();
    assert!(out_absent.status.success(), "{out_absent:?}");

    let token_file = mare_shared::paths::host_token_file();
    mare_shared::private::create_dir_all(token_file.parent().unwrap()).unwrap();
    std::fs::write(&token_file, "secret").unwrap();

    let err = Prepared::from_policy(p.clone(), ws).err().unwrap().to_string();
    assert!(err.contains("fs_host_protect"), "{err}");

    let mut accepted = p;
    accepted.accept_partial.push(Cap::FsHostProtect);
    let prep_partial = Prepared::from_policy(accepted, ws).unwrap();
    assert_eq!(prep_partial.report(&Lua::new()).unwrap().get::<String>("enforcement").unwrap(), "partial");
    let w_partial = prep_partial.wrap("cmd", &["/C".into(), "echo WINACL_PARTIAL".into()]);
    let out_partial = std::process::Command::new(&w_partial.prog).args(&w_partial.args).output().unwrap();
    assert!(out_partial.status.success(), "{out_partial:?}");
}

#[tokio::test]
async fn fs_walk_and_index_prune_host_token_dir_under_exec_ctx() {
    const CHILD: &str = "MARE_TEST_FS_WALK_PRUNE_HOST_TOKEN";
    let Ok(ws_str) = std::env::var(CHILD) else {
        run_with_mare_home_subprocess(CHILD, "fs_walk_and_index_prune_host_token_dir_under_exec_ctx");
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
}
