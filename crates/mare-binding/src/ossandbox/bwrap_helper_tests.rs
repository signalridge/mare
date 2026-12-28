use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn is_safe_exec_rejects_world_writable_and_non_executable_files() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("bin");
    std::fs::write(&f, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!is_safe_exec(&f), "non-executable file must be rejected");
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(!is_safe_exec(&f), "world-writable file must be rejected");
}

#[test]
fn has_symlink_ancestor_under_handles_relative_absolute_dotdot_and_loops() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let real = root.join("real");
    std::fs::create_dir_all(real.join("sub")).unwrap();
    // Relative symlink inside root
    let rel_link = root.join("rel_link");
    std::os::unix::fs::symlink("real", &rel_link).unwrap();
    assert!(has_symlink_ancestor_under(&rel_link.join("sub/file"), &root));
    // Absolute symlink inside root
    let abs_link = root.join("abs_link");
    std::os::unix::fs::symlink(&real, &abs_link).unwrap();
    assert!(has_symlink_ancestor_under(&abs_link.join("sub/file"), &root));
    // `.` and `..` without symlinks under root -> false
    assert!(!has_symlink_ancestor_under(&real.join("./sub/../sub/file"), &root));
    // Symlink loop does not hang
    let loop_a = root.join("loop_a");
    let loop_b = root.join("loop_b");
    std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
    std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();
    assert!(has_symlink_ancestor_under(&loop_a.join("child"), &root));
}

#[test]
fn openssh_system_include_works_inside_bwrap_userns() {
    let sys_cfg = Path::new("/etc/ssh/ssh_config");
    if !sys_cfg.exists() || which::which("ssh").is_err() || !bwrap_base_args().contains(&"--unshare-user") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let cfg = cwd.join("ssh_user_config");
    std::fs::write(&cfg, "Include /etc/ssh/ssh_config\nHost example.com\n  User tester\n").unwrap();
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o600)).unwrap();

    let host_out =
        std::process::Command::new("ssh").args(["-F", cfg.to_str().unwrap(), "-G", "example.com"]).output().unwrap();
    assert!(host_out.status.success(), "host ssh -G should succeed: {}", String::from_utf8_lossy(&host_out.stderr));

    let sys_cfg_target = dunce::canonicalize(sys_cfg).unwrap();
    let sys_cfg_target_s = sys_cfg_target.to_string_lossy().into_owned();
    let policy =
        Policy::build(Level::WorkspaceWrite, &cwd, &crate::ossandbox::SandboxSpec::network_only(true)).unwrap();
    let base_args = policy.bwrap_args(&cwd);
    assert!(base_args.contains(&"--unshare-user".to_string()), "expected --unshare-user in {base_args:?}");
    assert!(
        base_args.windows(3).any(|w| w[0] == "--ro-bind" && w[1].contains("bwrap-ssh") && w[2] == sys_cfg_target_s),
        "expected staged --ro-bind for {sys_cfg_target_s} in {base_args:?}"
    );

    let mut args = base_args.clone();
    args.extend([
        "--".into(),
        "ssh".into(),
        "-F".into(),
        cfg.to_string_lossy().into_owned(),
        "-G".into(),
        "example.com".into(),
    ]);
    let out = std::process::Command::new(bwrap_exec()).args(&args).output().unwrap();
    assert!(
        out.status.success(),
        "ssh inside bwrap userns failed (status={:?}): {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.lines().any(|l| l == "user tester"), "expected resolved ssh user: {stdout}");

    // Verify inside the entered user namespace that:
    // 1. `/proc/self/uid_map` maps only the current non-root UID (length 1; UID 0 unmapped),
    // 2. an unstaged host root-owned file (`/etc/passwd`) appears as unmapped overflowuid,
    // 3. `/etc/ssh/ssh_config` is owned by the current UID (staged user-owned bind),
    // 4. `/proc/self/mountinfo` mounts the target with read-only (`ro`) mount options,
    // 5. opening `/etc/ssh/ssh_config` for append fails with EROFS ("Read-only file system")
    //    even though the staged file itself is mode 0600 owned by the current user.
    let mut inspect_args = base_args;
    inspect_args.extend([
        "--".into(),
        "sh".into(),
        "-c".into(),
        "echo UID=$(id -u); \
             echo FILE_UID=$(stat -L -c %u /etc/ssh/ssh_config); \
             echo ROOT_FILE_UID=$(stat -c %u /etc/passwd); \
             echo UID_MAP=$(tr -s ' ' < /proc/self/uid_map); \
             awk -v target=\"$1\" '$5 == target { print \"MOUNT_OPTS=\" $6 }' /proc/self/mountinfo; \
             (exec 3>>/etc/ssh/ssh_config) 2>&1 || true"
            .into(),
        "sh".into(),
        sys_cfg_target_s,
    ]);
    let inspect = std::process::Command::new(bwrap_exec()).args(&inspect_args).output().unwrap();
    assert!(inspect.status.success(), "inspect script failed: {}", String::from_utf8_lossy(&inspect.stderr));
    let report = String::from_utf8_lossy(&inspect.stdout);
    let uid = report.lines().find_map(|l| l.strip_prefix("UID=")).expect("UID line");
    let file_uid = report.lines().find_map(|l| l.strip_prefix("FILE_UID=")).expect("FILE_UID line");
    let root_file_uid = report.lines().find_map(|l| l.strip_prefix("ROOT_FILE_UID=")).expect("ROOT_FILE_UID line");
    let uid_map = report.lines().find_map(|l| l.strip_prefix("UID_MAP=")).expect("UID_MAP line");
    let mount_opts = report.lines().find_map(|l| l.strip_prefix("MOUNT_OPTS=")).expect("MOUNT_OPTS line");
    assert_eq!(file_uid, uid, "staged /etc/ssh/ssh_config should be user-owned inside userns: {report}");
    assert_ne!(root_file_uid, "0", "host root-owned file must appear unmapped inside userns: {report}");
    assert_ne!(root_file_uid, uid, "host root-owned file must not match current user inside userns: {report}");
    let map_fields: Vec<&str> = uid_map.split_whitespace().collect();
    assert!(
        map_fields.len() == 3 && map_fields[0] == uid && map_fields[2] == "1",
        "expected single-UID unprivileged userns uid_map: {report}"
    );
    assert!(
        mount_opts.split(',').any(|o| o == "ro"),
        "expected read-only bind mount for /etc/ssh/ssh_config in mountinfo: {report}"
    );
    assert!(
        report.to_ascii_lowercase().contains("read-only file system"),
        "opening user-owned 0600 /etc/ssh/ssh_config for append must fail with EROFS: {report}"
    );
}

#[test]
fn openssh_staging_respects_deny_read_and_blocked_network() {
    let sys_cfg = Path::new("/etc/ssh/ssh_config");
    if !sys_cfg.exists() || !bwrap_uses_userns() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();

    // Network blocked (deny-all): must NOT stage /etc/ssh/ssh_config and must still unshare net.
    let blocked =
        Policy::build(Level::WorkspaceWrite, &cwd, &crate::ossandbox::SandboxSpec::network_only(false)).unwrap();
    let blocked_args = blocked.bwrap_args(&cwd);
    assert!(blocked_args.contains(&"--unshare-net".to_string()));
    assert!(
        !blocked_args.windows(3).any(|w| w[0] == "--ro-bind" && w[2] == "/etc/ssh/ssh_config"),
        "deny-all network policy should not stage /etc/ssh/ssh_config: {blocked_args:?}"
    );

    // Explicit deny_read on /etc/ssh/ssh_config: must NOT stage it, and /dev/null mask remains.
    let lua = mlua::Lua::new();
    let spec: mlua::Value = lua
        .load(r#"{ level = "workspace-write", network = true, deny_read = { "/etc/ssh/ssh_config" } }"#)
        .eval()
        .unwrap();
    let denied = Policy::from_lua(&lua, &spec, &cwd).unwrap().unwrap();
    let denied_args = denied.bwrap_args(&cwd);
    assert!(
        denied_args.windows(3).any(|w| w == ["--ro-bind", "/dev/null", "/etc/ssh/ssh_config"]),
        "deny_read mask must be present: {denied_args:?}"
    );
    assert!(
        !denied_args.windows(3).any(|w| w[0] == "--ro-bind" && w[1] != "/dev/null" && w[2] == "/etc/ssh/ssh_config"),
        "denied /etc/ssh/ssh_config must not be staged: {denied_args:?}"
    );
}

#[test]
fn openssh_staging_handles_config_d_and_rejects_unsafe_permissions() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let staging = root.join("staging");
    mare_shared::private::create_dir_all(&staging).unwrap();

    let main_cfg = root.join("ssh_config");
    let cfg_d = root.join("ssh_config.d");
    std::fs::create_dir_all(&cfg_d).unwrap();
    let safe_inc = cfg_d.join("10-safe.conf");
    let group_writable = cfg_d.join("20-group-write.conf");
    let world_writable = cfg_d.join("30-world-write.conf");

    std::fs::write(&main_cfg, "Include ssh_config.d/*.conf\n").unwrap();
    std::fs::write(&safe_inc, "SendEnv LANG\n").unwrap();
    std::fs::write(&group_writable, "ForwardAgent yes\n").unwrap();
    std::fs::write(&world_writable, "ForwardAgent yes\n").unwrap();

    std::fs::set_permissions(&main_cfg, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::set_permissions(&safe_inc, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::set_permissions(&group_writable, std::fs::Permissions::from_mode(0o664)).unwrap();
    std::fs::set_permissions(&world_writable, std::fs::Permissions::from_mode(0o666)).unwrap();

    let collected = collect_openssh_system_configs(&[&main_cfg], &[&cfg_d]);
    assert_eq!(collected, vec![main_cfg.clone(), safe_inc.clone(), group_writable.clone(), world_writable.clone()]);

    // SAFETY: `geteuid` has no preconditions.
    let euid = unsafe { libc::geteuid() };
    let staged_safe = stage_openssh_file(&staging, &safe_inc, Some(euid)).unwrap().unwrap();
    let meta = std::fs::symlink_metadata(&staged_safe).unwrap();
    assert_eq!(meta.uid(), euid);
    assert_eq!(meta.mode() & 0o777, 0o600);
    assert!(mare_shared::private::is_private_owned_file(&staged_safe));
    assert_eq!(std::fs::read_to_string(&staged_safe).unwrap(), "SendEnv LANG\n");

    assert_eq!(stage_openssh_file(&staging, &group_writable, Some(euid)).unwrap(), None);
    assert_eq!(stage_openssh_file(&staging, &world_writable, Some(euid)).unwrap(), None);
    assert_eq!(stage_openssh_file(&staging, &safe_inc, Some(euid.wrapping_add(1))).unwrap(), None);
}

#[test]
fn openssh_staging_resolves_symlinked_config_d_target_and_skips_dangling() {
    if !bwrap_base_args().contains(&"--unshare-user") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let staging = root.join("staging");
    mare_shared::private::create_dir_all(&staging).unwrap();

    let target_dir = root.join("usr_lib_systemd");
    let cfg_d = root.join("etc_ssh/ssh_config.d");
    std::fs::create_dir_all(&target_dir).unwrap();
    std::fs::create_dir_all(&cfg_d).unwrap();

    let real_target = target_dir.join("20-systemd-ssh-proxy.conf");
    std::fs::write(&real_target, "Host proxy-test\n  User proxyuser\n").unwrap();
    std::fs::set_permissions(&real_target, std::fs::Permissions::from_mode(0o644)).unwrap();

    let symlink_entry = cfg_d.join("20-systemd-ssh-proxy.conf");
    std::os::unix::fs::symlink(&real_target, &symlink_entry).unwrap();

    let dangling_entry = cfg_d.join("99-dangling.conf");
    std::os::unix::fs::symlink(root.join("missing/target.conf"), &dangling_entry).unwrap();

    // Collect skips dangling symlinks and keeps valid symlinked config entries.
    let collected = collect_openssh_system_configs(&[], &[&cfg_d]);
    assert_eq!(collected, vec![symlink_entry.clone()]);

    let mut policy =
        Policy::build(Level::WorkspaceWrite, &root, &crate::ossandbox::SandboxSpec::network_only(true)).unwrap();
    policy.exclude_slash_tmp = true;

    // Resolving produces the canonical physical target (never the symlink path itself).
    let resolved = resolve_openssh_bind_target(&policy, &symlink_entry, None);
    assert_eq!(resolved.as_deref(), Some(real_target.as_path()));
    assert_eq!(resolve_openssh_bind_target(&policy, &dangling_entry, None), None);

    // Explicit deny_read on either the symlink or its target prevents staging.
    let lua = mlua::Lua::new();
    lua.globals().set("DENY_LINK", symlink_entry.to_string_lossy().to_string()).unwrap();
    let spec: mlua::Value =
        lua.load(r#"{ level = "workspace-write", network = true, deny_read = { DENY_LINK } }"#).eval().unwrap();
    let denied_policy = Policy::from_lua(&lua, &spec, &root).unwrap().unwrap();
    assert_eq!(resolve_openssh_bind_target(&denied_policy, &symlink_entry, None), None);

    // SAFETY: `geteuid` has no preconditions.
    let euid = unsafe { libc::geteuid() };
    let staged = stage_openssh_file(&staging, &real_target, Some(euid)).unwrap().unwrap();
    assert_eq!(std::fs::read_to_string(&staged).unwrap(), "Host proxy-test\n  User proxyuser\n");

    // Reproduce why Ubuntu 24.04 failed: binding directly onto a symlink destination fails in
    // bwrap (exact error message differs across bubblewrap versions, so check exit status only).
    let mut bad_args: Vec<String> = bwrap_base_args().iter().map(|s| (*s).to_string()).collect();
    bad_args.extend([
        "--ro-bind".into(),
        staged.to_string_lossy().into_owned(),
        symlink_entry.to_string_lossy().into_owned(),
        "--".into(),
        "true".into(),
    ]);
    let bad_out = std::process::Command::new(bwrap_exec()).args(&bad_args).output().unwrap();
    assert!(
        !bad_out.status.success(),
        "binding directly onto an absolute symlink path in bwrap should fail (stderr={})",
        String::from_utf8_lossy(&bad_out.stderr)
    );

    // Binding onto the canonical target succeeds in bwrap, and following the symlink inside
    // the sandbox exposes the staged user-owned file cleanly to OpenSSH. Use distinct staged
    // contents when invoking `ssh -G` to prove OpenSSH reads the staged bind mount rather than
    // the underlying host target file.
    let staged_distinct = staging.join("distinct-staged.conf");
    mare_shared::paths::write_atomic_cache(
        &staged_distinct,
        b"Host proxy-test\n  User stageduser\n",
        mare_shared::paths::WriteMode::Private,
    )
    .unwrap();

    let user_cfg = root.join("user_ssh_config");
    std::fs::write(&user_cfg, format!("Include {}/*.conf\n", cfg_d.display())).unwrap();
    std::fs::set_permissions(&user_cfg, std::fs::Permissions::from_mode(0o600)).unwrap();

    let mut good_args: Vec<String> = bwrap_base_args().iter().map(|s| (*s).to_string()).collect();
    good_args.extend([
        "--ro-bind".into(),
        staged_distinct.to_string_lossy().into_owned(),
        real_target.to_string_lossy().into_owned(),
        "--".into(),
        "sh".into(),
        "-c".into(),
        "echo FILE_UID=$(stat -L -c %u \"$1\") && echo UID=$(id -u) && \
             awk -v target=\"$2\" '$5 == target { print \"MOUNT_OPTS=\" $6 }' /proc/self/mountinfo"
            .into(),
        "sh".into(),
        symlink_entry.to_string_lossy().into_owned(),
        real_target.to_string_lossy().into_owned(),
    ]);
    let good_out = std::process::Command::new(bwrap_exec()).args(&good_args).output().unwrap();
    assert!(
        good_out.status.success(),
        "binding onto canonical symlink target failed: {}",
        String::from_utf8_lossy(&good_out.stderr)
    );
    let report = String::from_utf8_lossy(&good_out.stdout);
    let uid = report.lines().find_map(|l| l.strip_prefix("UID=")).expect("UID");
    let file_uid = report.lines().find_map(|l| l.strip_prefix("FILE_UID=")).expect("FILE_UID");
    let mount_opts = report.lines().find_map(|l| l.strip_prefix("MOUNT_OPTS=")).expect("MOUNT_OPTS");
    assert_eq!(file_uid, uid, "symlink should resolve to user-owned staged file: {report}");
    assert!(mount_opts.split(',').any(|o| o == "ro"), "expected read-only mount on canonical target: {report}");

    if which::which("ssh").is_ok() {
        let mut ssh_args: Vec<String> = bwrap_base_args().iter().map(|s| (*s).to_string()).collect();
        ssh_args.extend([
            "--ro-bind".into(),
            staged_distinct.to_string_lossy().into_owned(),
            real_target.to_string_lossy().into_owned(),
            "--".into(),
            "ssh".into(),
            "-F".into(),
            user_cfg.to_string_lossy().into_owned(),
            "-G".into(),
            "proxy-test".into(),
        ]);
        let ssh_out = std::process::Command::new(bwrap_exec()).args(&ssh_args).output().unwrap();
        assert!(
            ssh_out.status.success(),
            "ssh -G through symlinked ssh_config.d entry failed: {}",
            String::from_utf8_lossy(&ssh_out.stderr)
        );
        let stdout = String::from_utf8_lossy(&ssh_out.stdout);
        assert!(
            stdout.lines().any(|l| l == "user stageduser"),
            "expected ssh -G to read staged bind content (user stageduser): {stdout}"
        );
    }
}

#[test]
fn tmpdir_symlink_under_slash_tmp_emits_setenv_to_mounted_target() {
    let ws_dir = tempfile::tempdir().unwrap();
    let ws_canon = dunce::canonicalize(ws_dir.path()).unwrap();
    let ext_dir = tempfile::tempdir().unwrap();
    let ext_canon = dunce::canonicalize(ext_dir.path()).unwrap();
    let ws_sub = ws_canon.join("ws-tmp");
    std::fs::create_dir_all(&ws_sub).unwrap();

    let link_holder = tempfile::Builder::new().prefix("mare-tmpdir-link-").tempdir_in("/tmp").unwrap();
    let tmp_link_ext = link_holder.path().join("ext-link");
    std::os::unix::fs::symlink(&ext_canon, &tmp_link_ext).unwrap();
    let tmp_link_ws = link_holder.path().join("ws-link");
    std::os::unix::fs::symlink(&ws_sub, &tmp_link_ws).unwrap();

    let policy =
        Policy::build(Level::WorkspaceWrite, &ws_canon, &crate::ossandbox::SandboxSpec::network_only(false)).unwrap();
    let ws_roots = policy.workspace_roots();

    // Symlink under /tmp pointing to external dir: binds target AND sets TMPDIR to mounted target.
    let act_ext = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(tmp_link_ext.as_os_str()), None);
    assert_eq!(act_ext.binds, vec![ext_canon.clone()]);
    assert_eq!(act_ext.setenv_tmpdir.as_deref(), Some(ext_canon.as_path()));

    let args_ext = policy.bwrap_args_with_plan_for_tmpdir(&ws_canon, None, None, Some(tmp_link_ext.as_os_str()));
    let ext_s = ext_canon.to_string_lossy().into_owned();
    assert!(args_ext.windows(3).any(|w| w == ["--bind", ext_s.as_str(), ext_s.as_str()]), "{args_ext:?}");
    assert!(args_ext.windows(3).any(|w| w == ["--setenv", "TMPDIR", ext_s.as_str()]), "{args_ext:?}");

    // Symlink under /tmp pointing inside workspace: workspace is already bind-mounted, still sets TMPDIR.
    let act_ws = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(tmp_link_ws.as_os_str()), None);
    assert!(act_ws.binds.is_empty());
    assert_eq!(act_ws.setenv_tmpdir.as_deref(), Some(ws_sub.as_path()));
    let args_ws = policy.bwrap_args_with_plan_for_tmpdir(&ws_canon, None, None, Some(tmp_link_ws.as_os_str()));
    let ws_sub_s = ws_sub.to_string_lossy().into_owned();
    assert!(args_ws.windows(3).any(|w| w == ["--setenv", "TMPDIR", ws_sub_s.as_str()]), "{args_ws:?}");

    // With exclude_slash_tmp = true, /tmp is not replaced so symlink remains visible (no --setenv).
    let mut excl_slash_tmp = policy.clone();
    excl_slash_tmp.exclude_slash_tmp = true;
    let act_no_tmpfs = bwrap_tmpdir_actions_for(&excl_slash_tmp, &ws_roots, Some(tmp_link_ext.as_os_str()), None);
    assert_eq!(act_no_tmpfs.setenv_tmpdir, None);

    // With pinned restricted reads that exclude ext_canon, ext_canon is not bind-mounted (no --setenv).
    let mut pinned = policy.clone();
    pinned.restrict_read = true;
    pinned.reads_pinned = true;
    pinned.readable = vec![ws_canon.clone()];
    let act_pinned = bwrap_tmpdir_actions_for(&pinned, &ws_roots, Some(tmp_link_ext.as_os_str()), None);
    assert!(act_pinned.binds.is_empty());
    assert_eq!(act_pinned.setenv_tmpdir, None);

    // Live bwrap smoke check: child observes mounted canonical TMPDIR instead of hidden /tmp symlink.
    if bwrap_base_args().contains(&"--unshare-user") {
        let mut live_args = args_ext;
        live_args.extend([
            "--".into(),
            "sh".into(),
            "-c".into(),
            "printf '%s' \"$TMPDIR\" && test -d \"$TMPDIR\"".into(),
        ]);
        let out =
            std::process::Command::new(bwrap_exec()).args(&live_args).env("TMPDIR", &tmp_link_ext).output().unwrap();
        assert!(
            out.status.success(),
            "live bwrap TMPDIR symlink check failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), ext_s);
    }
}

#[test]
fn tmpdir_symlink_to_slash_tmp_emits_setenv_slash_tmp() {
    let ws_dir = tempfile::tempdir().unwrap();
    let ws_canon = dunce::canonicalize(ws_dir.path()).unwrap();

    let link_holder = tempfile::Builder::new().prefix("mare-tmpdir-slash-").tempdir_in("/tmp").unwrap();
    let tmp_link_slash_tmp = link_holder.path().join("slash-tmp-link");
    std::os::unix::fs::symlink("/tmp", &tmp_link_slash_tmp).unwrap();

    let policy =
        Policy::build(Level::WorkspaceWrite, &ws_canon, &crate::ossandbox::SandboxSpec::network_only(false)).unwrap();
    let ws_roots = policy.workspace_roots();

    let act = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(tmp_link_slash_tmp.as_os_str()), None);
    assert!(act.binds.is_empty(), "must never bind host /tmp: {:?}", act.binds);
    assert_eq!(act.setenv_tmpdir.as_deref(), Some(Path::new("/tmp")));

    let args = policy.bwrap_args_with_plan_for_tmpdir(&ws_canon, None, None, Some(tmp_link_slash_tmp.as_os_str()));
    assert!(args.windows(3).any(|w| w == ["--setenv", "TMPDIR", "/tmp"]), "{args:?}");

    // Plain `/tmp` itself is already visible under `--tmpfs /tmp` and needs no `--setenv`.
    let act_plain = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(std::ffi::OsStr::new("/tmp")), None);
    assert!(act_plain.binds.is_empty());
    assert_eq!(act_plain.setenv_tmpdir, None);

    // With `exclude_slash_tmp = true`, host `/tmp` symlink stays visible (no `--setenv`).
    let mut excl = policy.clone();
    excl.exclude_slash_tmp = true;
    let act_excl = bwrap_tmpdir_actions_for(&excl, &ws_roots, Some(tmp_link_slash_tmp.as_os_str()), None);
    assert_eq!(act_excl.setenv_tmpdir, None);

    if bwrap_base_args().contains(&"--unshare-user") {
        let mut live_args = args;
        live_args.extend([
            "--".into(),
            "sh".into(),
            "-c".into(),
            "printf '%s' \"$TMPDIR\" && test -d \"$TMPDIR\"".into(),
        ]);
        let out = std::process::Command::new(bwrap_exec())
            .args(&live_args)
            .env("TMPDIR", &tmp_link_slash_tmp)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "live bwrap TMPDIR=/tmp/symlink_to_slash_tmp failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "/tmp");
    }
}

#[test]
fn tmpdir_dotdot_through_slash_tmp_alias_emits_setenv_slash_tmp() {
    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let ws_dir = tempfile::tempdir().unwrap();
    let ws_canon = dunce::canonicalize(ws_dir.path()).unwrap();

    let target_in_tmp = tempfile::Builder::new().prefix("mare-tmpdir-dotdot-sub-").tempdir_in("/tmp").unwrap();
    let alias = PathBuf::from(format!("/tmp/mare-tmpdir-alias-{}", std::process::id()));
    let _cleanup = RemoveOnDrop(alias.clone());
    let _ = std::fs::remove_file(&alias);
    std::os::unix::fs::symlink(target_in_tmp.path(), &alias).unwrap();
    let raw_tmpdir = alias.join("..");

    let policy =
        Policy::build(Level::WorkspaceWrite, &ws_canon, &crate::ossandbox::SandboxSpec::network_only(false)).unwrap();
    let ws_roots = policy.workspace_roots();

    let act = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(raw_tmpdir.as_os_str()), None);
    assert!(act.binds.is_empty(), "must never bind host /tmp: {:?}", act.binds);
    assert_eq!(act.setenv_tmpdir.as_deref(), Some(Path::new("/tmp")));

    let args = policy.bwrap_args_with_plan_for_tmpdir(&ws_canon, None, None, Some(raw_tmpdir.as_os_str()));
    assert!(args.windows(3).any(|w| w == ["--setenv", "TMPDIR", "/tmp"]), "{args:?}");
}

#[test]
fn tmpdir_dotdot_via_parent_into_slash_tmp_alias_emits_setenv_slash_tmp() {
    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let ws_dir = tempfile::tempdir().unwrap();
    let ws_canon = dunce::canonicalize(ws_dir.path()).unwrap();

    let alias_name = format!("mare-tmpdir-var-dotdot-alias-{}", std::process::id());
    let alias = PathBuf::from("/tmp").join(&alias_name);
    let _cleanup = RemoveOnDrop(alias.clone());
    let _ = std::fs::remove_file(&alias);
    std::os::unix::fs::symlink("/tmp", &alias).unwrap();
    let raw_tmpdir = PathBuf::from(format!("/var/../tmp/{alias_name}"));

    let policy =
        Policy::build(Level::WorkspaceWrite, &ws_canon, &crate::ossandbox::SandboxSpec::network_only(false)).unwrap();
    let ws_roots = policy.workspace_roots();

    let act = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(raw_tmpdir.as_os_str()), None);
    assert!(act.binds.is_empty(), "must never bind host /tmp: {:?}", act.binds);
    assert_eq!(act.setenv_tmpdir.as_deref(), Some(Path::new("/tmp")));

    let args = policy.bwrap_args_with_plan_for_tmpdir(&ws_canon, None, None, Some(raw_tmpdir.as_os_str()));
    assert!(args.windows(3).any(|w| w == ["--setenv", "TMPDIR", "/tmp"]), "{args:?}");
}

#[test]
fn tmpdir_dotdot_through_slash_tmp_workspace_symlink_emits_setenv_workspace() {
    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let ws_dir = tempfile::tempdir().unwrap();
    let ws_canon = dunce::canonicalize(ws_dir.path()).unwrap();
    let ws_sub = ws_canon.join("sub");
    std::fs::create_dir_all(&ws_sub).unwrap();

    let alias_name = format!("mare-tmpdir-ws-dotdot-alias-{}", std::process::id());
    let alias = PathBuf::from("/tmp").join(&alias_name);
    let _cleanup = RemoveOnDrop(alias.clone());
    let _ = std::fs::remove_file(&alias);
    std::os::unix::fs::symlink(&ws_sub, &alias).unwrap();

    let policy =
        Policy::build(Level::WorkspaceWrite, &ws_canon, &crate::ossandbox::SandboxSpec::network_only(false)).unwrap();
    let ws_roots = policy.workspace_roots();
    let ws_s = ws_canon.to_string_lossy().into_owned();

    for raw_tmpdir in [alias.join(".."), PathBuf::from(format!("/var/../tmp/{alias_name}/.."))] {
        let act = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(raw_tmpdir.as_os_str()), None);
        assert!(act.binds.is_empty(), "workspace is already mounted: {raw_tmpdir:?} {:?}", act.binds);
        assert_eq!(
            act.setenv_tmpdir.as_deref(),
            Some(ws_canon.as_path()),
            "expected setenv TMPDIR={ws_canon:?} for {raw_tmpdir:?}"
        );

        let args = policy.bwrap_args_with_plan_for_tmpdir(&ws_canon, None, None, Some(raw_tmpdir.as_os_str()));
        assert!(
            args.windows(3).any(|w| w == ["--setenv", "TMPDIR", ws_s.as_str()]),
            "missing --setenv TMPDIR {ws_s} for {raw_tmpdir:?}: {args:?}"
        );
    }
}

#[test]
fn tmpdir_double_dotdot_through_var_and_slash_tmp_symlink_emits_setenv_workspace() {
    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let ws_dir = tempfile::tempdir().unwrap();
    let ws_canon = dunce::canonicalize(ws_dir.path()).unwrap();
    let ws_nested = ws_canon.join("a/b");
    std::fs::create_dir_all(&ws_nested).unwrap();

    let alias_name = format!("mare-tmpdir-ws-dotdot2-alias-{}", std::process::id());
    let alias = PathBuf::from("/tmp").join(&alias_name);
    let _cleanup = RemoveOnDrop(alias.clone());
    let _ = std::fs::remove_file(&alias);
    std::os::unix::fs::symlink(&ws_nested, &alias).unwrap();

    let policy =
        Policy::build(Level::WorkspaceWrite, &ws_canon, &crate::ossandbox::SandboxSpec::network_only(false)).unwrap();
    let ws_roots = policy.workspace_roots();
    let ws_s = ws_canon.to_string_lossy().into_owned();

    let raw_tmpdir = PathBuf::from(format!("/var/../tmp/{alias_name}/../.."));
    assert_eq!(mare_shared::paths::lexical(&raw_tmpdir), Path::new("/"));
    let act = bwrap_tmpdir_actions_for(&policy, &ws_roots, Some(raw_tmpdir.as_os_str()), None);
    assert!(act.binds.is_empty(), "workspace is already mounted: {raw_tmpdir:?} {:?}", act.binds);
    assert_eq!(
        act.setenv_tmpdir.as_deref(),
        Some(ws_canon.as_path()),
        "expected setenv TMPDIR={ws_canon:?} for {raw_tmpdir:?}"
    );

    let args = policy.bwrap_args_with_plan_for_tmpdir(&ws_canon, None, None, Some(raw_tmpdir.as_os_str()));
    assert!(
        args.windows(3).any(|w| w == ["--setenv", "TMPDIR", ws_s.as_str()]),
        "missing --setenv TMPDIR {ws_s} for {raw_tmpdir:?}: {args:?}"
    );
}
