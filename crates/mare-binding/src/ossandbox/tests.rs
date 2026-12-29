use super::*;
use std::path::Path;

use super::access::host_of;
use super::caps::narrow;

#[test]
fn independent_lua_vms_keep_their_own_policies_when_threads_interleave() {
    use std::sync::{Arc, Barrier};
    let root = tempfile::tempdir().unwrap();
    let dirs: Vec<_> = (0..3)
        .map(|i| {
            let p = root.path().join(i.to_string());
            std::fs::create_dir(&p).unwrap();
            p
        })
        .collect();
    let barrier = Arc::new(Barrier::new(3));
    let handles: Vec<_> = dirs
        .into_iter()
        .enumerate()
        .map(|(i, dir)| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let lua = Lua::new();
                let proc = lua.create_table().unwrap();
                install(&lua, &proc, dir.to_string_lossy().into_owned()).unwrap();
                lua.globals().set("sandbox", proc.get::<Table>("sandbox").unwrap()).unwrap();
                lua.globals().set("target", dir.join("result.txt").to_string_lossy().into_owned()).unwrap();
                if i == 0 {
                    lua.load(r#"sandbox.set_current({level="read-only"})"#).exec().unwrap();
                }
                barrier.wait();
                if i == 1 {
                    lua.load(r#"sandbox.set_current({level="workspace-write", network=true})"#).exec().unwrap();
                }
                barrier.wait();
                let after_first: String =
                    lua.load("local p = sandbox.current() return p and p.level or 'none'").eval().unwrap();
                let gen_before: u64 = lua.load("return sandbox.generation()").eval().unwrap();
                barrier.wait();
                if i == 2 {
                    lua.load("sandbox.set_current(false)").exec().unwrap();
                }
                barrier.wait();
                let after_second: String =
                    lua.load("local p = sandbox.current() return p and p.level or 'none'").eval().unwrap();
                let gen_after: u64 = lua.load("return sandbox.generation()").eval().unwrap();
                let can_write: bool = lua.load("return sandbox.check('write', target)").eval().unwrap();
                (after_first, after_second, gen_before, gen_after, can_write)
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!((&*results[0].0, &*results[0].1), ("read-only", "read-only"), "parent policy changed");
    assert_eq!((&*results[1].0, &*results[1].1), ("workspace-write", "workspace-write"), "first child policy changed");
    assert_eq!(results[2].1, "none", "second child policy changed");
    assert_eq!(results[0].2, results[0].3, "a sibling must not invalidate parent approvals");
    assert_eq!(results[1].2, results[1].3, "a sibling must not invalidate child approvals");
    assert!(!results[0].4 && results[1].4 && results[2].4, "each VM checks its own policy");
}

fn ws(cwd: &Path, extra: &[&Path]) -> Policy {
    // network open: these tests are about file roots (a missing network would be blocked)
    let mut p = Policy::build(Level::WorkspaceWrite, cwd, &crate::ossandbox::SandboxSpec::network_only(true)).unwrap();
    p.extra = extra.iter().map(|e| validate_root(e).unwrap()).collect();
    p.writable = p.compute_writable();
    p
}

#[test]
fn levels_and_markers() {
    use Level::*;
    assert_eq!(Level::parse("full-access").unwrap(), FullAccess);
    assert!(ReadOnly < WorkspaceWrite && WorkspaceWrite < FullAccess);
    assert_eq!(WorkspaceWrite.marker(), "[sandbox: file access denied under workspace-write mode]");
}

/// the MARE_SANDBOX_CAPS override is intersected with the probed set —
/// declaring a dimension the backend lacks never grants it.
#[test]
fn declared_capabilities_only_narrow_the_probed_set() {
    use Cap::*;
    // bubblewrap's probed set; the override names fs_read and net_proxy it can't enforce
    let bwrap = vec![FsWrite, NetBlock, UnixSocket];
    assert_eq!(narrow(bwrap.clone(), Some(&[FsRead, FsWrite, NetProxy])), vec![FsWrite]);
    assert_eq!(narrow(bwrap.clone(), Some(&[])), vec![]);
    assert_eq!(narrow(bwrap.clone(), None), bwrap);
    // process spawning is not a sandbox dimension: not a capability name
    assert!(Cap::parse_accept("spawn").is_err());
}

#[test]
fn extra_roots_must_be_physical_dirs() {
    let d = tempfile::tempdir().unwrap();
    let real = dunce::canonicalize(d.path()).unwrap();
    std::fs::create_dir(real.join("dir")).unwrap();
    std::fs::write(real.join("file"), "").unwrap();
    std::os::unix::fs::symlink(real.join("dir"), real.join("link")).unwrap();
    assert!(validate_root(&real.join("dir")).is_ok());
    for bad in ["file", "link", "missing"] {
        let e = validate_root(&real.join(bad)).unwrap_err();
        assert!(e.starts_with(SANDBOX_INVALID_ROOT), "{bad}: {e}");
    }
    assert!(validate_root(Path::new("relative/dir")).is_err());
    // swapped for a symlink between calls → refused at the next spawn
    let p = ws(&real, &[&real.join("dir")]);
    assert!(p.revalidate().is_ok());
    std::fs::rename(real.join("dir"), real.join("dir2")).unwrap();
    std::os::unix::fs::symlink(real.join("dir2"), real.join("dir")).unwrap();
    assert!(p.revalidate().is_err());
}

/// the base seccomp set holds even with no socket family blocked (peer batch five item 5)
#[test]
#[cfg(target_os = "linux")]
fn base_seccomp_refuses_ptrace_without_a_socket_block() {
    use std::os::unix::process::CommandExt;
    let f = seccomp_filter(SocketBlock::default()).unwrap();
    let mut c = std::process::Command::new("true");
    // SAFETY: only syscalls in the forked child before exec
    unsafe {
        c.pre_exec(move || {
            child_restrict(None, Some(&f))?;
            if libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) == 0 {
                return Err(std::io::Error::other("ptrace allowed"));
            }
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EPERM) => Ok(()),
                _ => Err(std::io::Error::other("ptrace failed for another reason")),
            }
        });
    }
    assert!(c.status().unwrap().success());
}

#[test]
#[cfg(target_os = "linux")]
fn seccomp_allows_netlink_route_only_when_enabled_and_blocks_other_netlink_and_vsock() {
    use std::os::unix::process::CommandExt;
    let f = seccomp_filter(SocketBlock { unix: true, inet: false, netlink_route: true }).unwrap();
    let mut c = std::process::Command::new("true");
    // SAFETY: only syscalls in the forked child before exec
    unsafe {
        c.pre_exec(move || {
            child_restrict(None, Some(&f))?;
            let nl_route = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE);
            if nl_route < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::close(nl_route);
            if libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_KOBJECT_UEVENT) >= 0 {
                return Err(std::io::Error::other("NETLINK_KOBJECT_UEVENT allowed"));
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
                return Err(std::io::Error::other("expected EPERM for non-route netlink"));
            }
            if libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) >= 0 {
                return Err(std::io::Error::other("AF_VSOCK allowed"));
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
                return Err(std::io::Error::other("expected EPERM for AF_VSOCK"));
            }
            Ok(())
        });
    }
    assert!(c.status().unwrap().success());
}

#[test]
#[cfg(unix)]
fn link_dotdot_resolves_like_the_kernel_and_is_refused() {
    // ws/link -> outside/sub: `ws/link/../x` is outside/x for the kernel, so it must not be
    // checked as ws/x (peer review batch five #1:148-175)
    let d = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(d.path()).unwrap();
    let ws_dir = root.join("ws");
    let outside = root.join("outside");
    std::fs::create_dir_all(outside.join("sub")).unwrap();
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::os::unix::fs::symlink(outside.join("sub"), ws_dir.join("link")).unwrap();
    assert_eq!(resolve(&ws_dir.join("link/../x")).unwrap(), outside.join("x"));
    assert_eq!(resolve(&ws_dir.join("link/f")).unwrap(), outside.join("sub/f"));
    let p = ws(&ws_dir, &[]);
    // (the temp dir itself is writable in tests, so compare with the physical target: the
    // check must be the one for outside/x, not for ws/x)
    assert_eq!(p.can_write(&ws_dir.join("link/../x")), p.can_write(&outside.join("x")));
    assert!(!p.can_write(&ws_dir.join("link/../../../../../../../etc/mare-x")));
    assert!(!p.can_write(&ws_dir.join("plain/../x")), "a parent after a missing directory is ambiguous");
    // .GIT is.git where the file system is case-insensitive
    std::fs::create_dir_all(ws_dir.join(".git")).unwrap();
    if cfg!(target_os = "macos") {
        assert!(!p.can_write(&ws_dir.join(".GIT/config")));
    }
    assert!(!p.can_write(&ws_dir.join(".git/config")));
    // .mare is protected before it exists and after it is created.
    assert!(!p.can_write(&ws_dir.join(".mare/init.lua")));
    std::fs::create_dir(ws_dir.join(".mare")).unwrap();
    assert!(!p.can_write(&ws_dir.join(".mare/init.lua")));
}

#[cfg(unix)]
#[test]
fn symlinked_metadata_is_protected_after_path_resolution() {
    let d = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(d.path()).unwrap();
    std::fs::create_dir(root.join("actual-mare")).unwrap();
    std::fs::create_dir(root.join("actual-git")).unwrap();
    std::os::unix::fs::symlink(root.join("actual-mare"), root.join(".mare")).unwrap();
    std::os::unix::fs::symlink(root.join("actual-git"), root.join(".git")).unwrap();
    let policy = ws(&root, &[]);
    assert!(!policy.can_write(&root.join(".mare/init.lua")));
    assert!(!policy.can_write(&root.join("actual-mare/init.lua")));
    assert!(!policy.can_write(&root.join(".git/config")));
    assert!(!policy.can_write(&root.join("actual-git/config")));
}

/// `.agents/skills` is a trust-gated project resource, so a confined command must not plant
/// skills there, nor create `.agents` to do so (#1159). Ported from Codex
/// `protocol/src/permissions_tests.rs:859-904` (`filesystem_policy_blocks_protected_metadata_path_writes_by_default`)
/// and `protocol/src/permissions.rs:1072` (`.agents` is a project-root read-only carveout).
#[test]
fn agents_dir_is_protected_in_writable_roots() {
    let d = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(d.path()).unwrap();
    let ws_dir = root.join("ws");
    let extra = root.join("extra");
    for dir in [&ws_dir, &extra] {
        std::fs::create_dir_all(dir.join(".agents/skills")).unwrap();
    }
    let p = ws(&ws_dir, &[&extra]);
    for dir in [&ws_dir, &extra] {
        assert!(!p.can_write(&dir.join(".agents/skills/evil/SKILL.md")), "{}", dir.display());
        assert!(p.can_write(&dir.join("ordinary.txt")));
    }
    let bare = root.join("bare");
    std::fs::create_dir(&bare).unwrap();
    let p = ws(&bare, &[]);
    assert!(!p.can_write(&bare.join(".agents/skills/evil/SKILL.md")), "a missing .agents must stay protected");
    assert!(p.can_write(&bare.join("ordinary.txt")));
    #[cfg(unix)]
    {
        let linked = root.join("linked");
        std::fs::create_dir_all(root.join("actual-agents")).unwrap();
        std::fs::create_dir(&linked).unwrap();
        std::os::unix::fs::symlink(root.join("actual-agents"), linked.join(".agents")).unwrap();
        let p = ws(&linked, &[]);
        assert!(!p.can_write(&linked.join(".agents/skills/evil/SKILL.md")));
        assert!(!p.can_write(&root.join("actual-agents/skills/evil/SKILL.md")));
    }
}

#[test]
fn write_check_and_classify() {
    let d = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(d.path()).unwrap();
    let p = ws(&cwd, &[]);
    assert!(p.can_write(&cwd.join("new/dir/file.txt")));
    assert!(!p.can_write(Path::new("/etc/hosts")));
    assert!(resolve(&cwd.join("a/../b")).is_err(), "parent after a missing directory is rejected");
    assert!(!p.can_write(Path::new("/usr/local/../escape")));
    assert!(p.can_write(Path::new("/dev/null")));
    let d = p.check("write", "/etc/mare-x", &cwd).unwrap_err();
    // the resolved path (`/private/etc/…` on macOS) is named
    let named = d.path.clone().unwrap();
    assert!(named.ends_with("etc/mare-x"), "{named}");
    assert_eq!(p.denial_marker(&d), format!("[sandbox: file access denied under workspace-write mode: write {named}]"));
    let unnamed = Denial { path: None, ..d.clone() };
    assert_eq!(p.denial_marker(&unnamed), "[sandbox: file access denied under workspace-write mode]");
    let ro = p.with_level(Level::ReadOnly).unwrap();
    assert!(ro.check("write", "x.txt", &cwd).is_err());
    assert!(p.with_level(Level::FullAccess).is_none());
    let b = Backend::Seatbelt;
    let d = classify(&p, &cwd, "touch: /etc/mare-x: Operation not permitted", None, b).unwrap();
    assert_eq!((d.kind, d.path.as_deref()), ("write", Some("/etc/mare-x")));
    // bwrap reports EROFS
    let d = classify(&p, &cwd, "touch: cannot touch '/usr/x': Read-only file system", None, Backend::Bwrap);
    assert_eq!(d.unwrap().path.as_deref(), Some("/usr/x"));
    let d = classify(&p, &cwd, "touch: cannot touch '/usr/with space/x': Read-only file system", None, Backend::Bwrap);
    assert_eq!(d.as_ref().map(|d| (d.kind, d.path.as_deref())), Some(("write", Some("/usr/with space/x"))));
    let d = classify(&p, &cwd, "Read-only file system", None, Backend::Bwrap);
    assert_eq!(d.as_ref().map(|d| (d.kind, d.path.as_deref())), Some(("write", None)));
    for line in [
        "zsh: read-only file system: rel.txt",
        "bash: rel.txt: Read-only file system",
        "/bin/bash: line 2: rel.txt: Read-only file system",
        "/bin/sh: 1: cannot create rel.txt: Read-only file system",
        "touch: cannot touch 'rel.txt': Read-only file system",
    ] {
        let d = classify(&ro, &cwd, line, None, Backend::Bwrap).unwrap();
        assert_eq!(d.kind, "write", "{line}");
        assert_eq!(d.path.as_deref(), Some(cwd.join("rel.txt").to_str().unwrap()), "{line}");
    }
    // an EPERM inside the workspace is the program's problem, not the sandbox's
    assert!(classify(&p, &cwd, &format!("chmod: {}/f: Operation not permitted", cwd.display()), None, b).is_none());
    assert!(classify(&p, &cwd, "error: no such file", None, b).is_none());
    // open network: a refused connection is an ordinary failure
    assert!(classify(&p, &cwd, "curl: (7) Failed to connect to localhost port 1", None, b).is_none());
    assert_eq!(host_of("https://user@crates.io:443/api"), "crates.io");
    assert_eq!(host_of("[::1]:80"), "::1");
}

#[test]
fn bwrap_profile() {
    let d = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(d.path()).unwrap();
    let a = ws(&cwd, &[]).bwrap_args(&cwd).join(" ");
    assert!(
        a.starts_with(
            "--ro-bind / / --dev /dev --unshare-pid --proc /proc --die-with-parent --unshare-ipc --cap-drop ALL"
        ),
        "{a}"
    );
    assert!(!a.contains("--new-session"), "bwrap must not pass --new-session (breaks PTY ^C / job control): {a}");
    assert!(a.contains("--tmpfs /tmp"), "{a}");
    // the workspace bind comes after the /tmp tmpfs so a workspace under /tmp stays visible
    assert!(a.find("--tmpfs").unwrap() < a.find(&format!("--bind {}", cwd.display())).unwrap());
    let ro = ws(&cwd, &[]).with_level(Level::ReadOnly).unwrap().bwrap_args(&cwd).join(" ");
    assert!(!ro.contains("--tmpfs /tmp") && !ro.contains("--bind "), "{ro}");
    let token_file = mare_shared::paths::host_token_file();
    let host_dir = token_file.parent().unwrap().to_string_lossy();
    assert!(ro.contains(&format!("--perms 000 --tmpfs {host_dir} --remount-ro {host_dir}")), "{ro}");
}

/// Linux `net_proxy`: through the bridge the network namespace is unshared and the bridge's
/// paths are bound read-only after the /tmp tmpfs and before the read seal; without it (an
/// accepted partial policy) a filtered network keeps the host's namespace.
#[test]
fn bwrap_bridge_unshares_the_network_and_binds_before_the_seal() {
    let d = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(d.path()).unwrap();
    let lua = Lua::new();
    let t: Table = lua.load(r#"return { allow = { "example.com" } }"#).eval().unwrap();
    let mut p = ws(&cwd, &[]);
    p.network = Network::Proxy(NetPolicy::from_lua(&t).unwrap());
    let (sock, helper) = (Path::new("/run/user/1/mare-netproxy-1-0"), Path::new("/usr/bin/mare"));
    for restrict_read in [false, true] {
        p.restrict_read = restrict_read;
        let a = p.bwrap_args_with(&cwd, Some(&[sock, helper]));
        let at = |w: &[&str]| a.windows(w.len()).position(|x| x == w);
        let bind = at(&["--ro-bind", "/run/user/1/mare-netproxy-1-0", "/run/user/1/mare-netproxy-1-0"]).unwrap();
        assert!(at(&["--ro-bind", "/usr/bin/mare", "/usr/bin/mare"]).is_some(), "{a:?}");
        assert!(at(&["--unshare-net"]).is_some(), "{a:?}");
        assert!(at(&["--tmpfs", "/tmp"]).unwrap() < bind, "{a:?}");
        if let Some(seal) = at(&crate::read_mask::BWRAP_SEAL) {
            assert!(bind < seal, "{a:?}");
        }
    }
    p.restrict_read = false;
    assert!(!p.bwrap_args(&cwd).contains(&"--unshare-net".to_string()), "partial: no bridge, no unshare");
    p.network = Network::Proxy(NetPolicy::deny_all());
    assert!(p.bwrap_args(&cwd).contains(&"--unshare-net".to_string()));
}

#[test]
fn bwrap_and_landlock_grant_external_git_without_synthesizing_git_mare() {
    let d = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(d.path()).unwrap();
    let ws_dir = root.join("ws");
    let ext_git = root.join("ext-repo/.git");
    std::fs::create_dir_all(ws_dir.join(".git")).unwrap();
    std::fs::create_dir_all(&ext_git).unwrap();

    let p = ws(&ws_dir, &[&ext_git]);
    assert!(p.can_write(&ext_git.join("FETCH_HEAD")));
    assert!(!p.can_write(&ws_dir.join(".git/FETCH_HEAD")));
    assert!(!p.protected_subpaths().contains(&ext_git.join(".mare")));

    let bwrap_args = p.bwrap_args(&ws_dir);
    let ext_s = ext_git.to_string_lossy().into_owned();
    assert!(
        bwrap_args.windows(3).any(|w| w == ["--bind", ext_s.as_str(), ext_s.as_str()]),
        "granted external .git must be bind-mounted rw: {bwrap_args:?}"
    );
    assert!(
        !bwrap_args.iter().any(|arg| arg.contains(&ext_git.join(".mare").to_string_lossy().into_owned())),
        "must not mount .mare inside granted .git: {bwrap_args:?}"
    );

    let ll = p.landlock_grants();
    assert!(ll.rw.contains(&ext_git), "Landlock rw grants must include external .git: {ll:?}");

    #[cfg(target_os = "linux")]
    if backend() == Backend::Bwrap {
        let prepared = Prepared::from_policy(p, &ws_dir).unwrap();
        assert!(!ext_git.join(".mare").exists(), "Prepared must never create .mare inside external .git");
        drop(prepared);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_tmpdir_actions_binds_external_and_materializes_under_tmp_without_replacing_tmpfs() {
    let d = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(d.path()).unwrap();
    let cwd = root.join("ws");
    let ext_tmp = root.join("ext-tmp");
    let nested_in_ws = cwd.join("sub-tmp");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&ext_tmp).unwrap();
    std::fs::create_dir_all(&nested_in_ws).unwrap();

    let sub_under_tmp = tempfile::Builder::new().prefix("mare-772-sub-").tempdir_in("/tmp").unwrap();
    let sub_canon = dunce::canonicalize(sub_under_tmp.path()).unwrap();
    let missing_under_tmp = Path::new("/tmp").join(format!("mare-772-missing-{}", std::process::id())).join("nested");
    assert!(!missing_under_tmp.exists());

    let p = ws(&cwd, &[]);
    let ws_roots = p.workspace_roots();

    // External absolute TMPDIR -> --bind
    let act_ext = super::bwrap::bwrap_tmpdir_actions_for(&p, &ws_roots, Some(ext_tmp.as_os_str()), None);
    assert_eq!(act_ext.binds, vec![ext_tmp.clone()]);
    assert!(act_ext.dirs.is_empty());

    // Existing subdirectory under /tmp -> --bind (mounted after --tmpfs /tmp)
    let act_sub = super::bwrap::bwrap_tmpdir_actions_for(&p, &ws_roots, Some(sub_canon.as_os_str()), None);
    assert_eq!(act_sub.binds, vec![sub_canon]);
    assert!(act_sub.dirs.is_empty());

    // Nonexistent subdirectory under /tmp -> --dir inside private --tmpfs /tmp
    let act_missing = super::bwrap::bwrap_tmpdir_actions_for(&p, &ws_roots, Some(missing_under_tmp.as_os_str()), None);
    assert!(act_missing.binds.is_empty());
    assert_eq!(act_missing.dirs, vec![missing_under_tmp.clone()]);

    // Literal /tmp must never bind host /tmp over private --tmpfs /tmp
    let act_slash_tmp = super::bwrap::bwrap_tmpdir_actions_for(&p, &ws_roots, Some(std::ffi::OsStr::new("/tmp")), None);
    assert!(act_slash_tmp.binds.is_empty() && act_slash_tmp.dirs.is_empty());

    // Empty / relative / inside-workspace TMPDIR -> no extra binds or dirs
    let act_rel = super::bwrap::bwrap_tmpdir_actions_for(&p, &ws_roots, Some(std::ffi::OsStr::new("rel/tmp")), None);
    assert!(act_rel.binds.is_empty() && act_rel.dirs.is_empty());
    let act_ws = super::bwrap::bwrap_tmpdir_actions_for(&p, &ws_roots, Some(nested_in_ws.as_os_str()), None);
    assert!(act_ws.binds.is_empty() && act_ws.dirs.is_empty());

    // exclude_tmpdir_env_var = true skips TMPDIR binds and dirs
    let mut no_tmpdir = ws(&cwd, &[]);
    no_tmpdir.exclude_tmpdir_env_var = true;
    let act_excl_ext = super::bwrap::bwrap_tmpdir_actions_for(&no_tmpdir, &ws_roots, Some(ext_tmp.as_os_str()), None);
    let act_excl_missing =
        super::bwrap::bwrap_tmpdir_actions_for(&no_tmpdir, &ws_roots, Some(missing_under_tmp.as_os_str()), None);
    assert!(act_excl_ext.binds.is_empty() && act_excl_ext.dirs.is_empty());
    assert!(act_excl_missing.binds.is_empty() && act_excl_missing.dirs.is_empty());

    // Pinned restricted reads must not bind an unreadable host TMPDIR
    let mut pinned = ws(&cwd, &[]);
    pinned.restrict_read = true;
    pinned.reads_pinned = true;
    pinned.readable = vec![cwd.clone()];
    let act_pinned = super::bwrap::bwrap_tmpdir_actions_for(&pinned, &ws_roots, Some(ext_tmp.as_os_str()), None);
    assert!(act_pinned.binds.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_tmpdir_binds_and_isolates_private_tmp_in_live_child() {
    const CHILD_MODE: &str = "MARE_TEST_BWRAP_TMPDIR_MODE";
    const CHILD_WS: &str = "MARE_TEST_BWRAP_TMPDIR_WS";
    const CHILD_MARKER_FILE: &str = "MARE_TEST_BWRAP_TMPDIR_HOST_MARKER";

    let Ok(mode) = std::env::var(CHILD_MODE) else {
        if !expect::require("bwrap_tmpdir_binds_and_isolates_private_tmp_in_live_child", backend().name(), &["bwrap"]) {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(d.path()).unwrap();
        let mare_home = root.join("mare-home");
        let ext_tmp = root.join("ext-tmp");
        std::fs::create_dir_all(&mare_home).unwrap();
        std::fs::create_dir_all(&ext_tmp).unwrap();

        let sub_under_tmp = tempfile::Builder::new().prefix("mare-772-live-sub-").tempdir_in("/tmp").unwrap();
        let sub_canon = dunce::canonicalize(sub_under_tmp.path()).unwrap();
        let host_slash_tmp_marker =
            tempfile::Builder::new().prefix("mare-772-host-tmp-only-").tempfile_in("/tmp").unwrap();
        let missing_dir_base = Path::new("/tmp").join(format!("mare-772-missing-live-{}", std::process::id()));
        let missing_under_tmp = missing_dir_base.join("nested");
        assert!(!missing_dir_base.exists());

        let run_case = |case_mode: &str,
                        case_mare_home: &Path,
                        case_ws: Option<&Path>,
                        tmpdir_val: &Path,
                        expected_marker: &str| {
            let owned_ws;
            let case_ws = match case_ws {
                Some(ws) => ws,
                None => {
                    owned_ws = root.join(format!("ws-{case_mode}"));
                    std::fs::create_dir_all(&owned_ws).unwrap();
                    &owned_ws
                }
            };
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ossandbox::tests::bwrap_tmpdir_binds_and_isolates_private_tmp_in_live_child",
                    "--nocapture",
                ])
                .env(CHILD_MODE, case_mode)
                .env(CHILD_WS, case_ws)
                .env(CHILD_MARKER_FILE, host_slash_tmp_marker.path())
                .env("MARE_HOME", case_mare_home)
                .env("TMPDIR", tmpdir_val)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success() && stdout.contains(expected_marker),
                "case {case_mode} failed: status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                out.status
            );
        };

        // 1. External TMPDIR: bound rw, host /tmp marker remains hidden inside private --tmpfs /tmp
        run_case("ext", &mare_home, None, &ext_tmp, "TMPDIR_EXT_OK");
        assert_eq!(std::fs::read_to_string(ext_tmp.join("child.txt")).unwrap(), "ext-ok\n");
        assert!(!Path::new("/tmp/mare-772-child-only").exists());

        // 2. Existing TMPDIR under /tmp: bound rw after --tmpfs /tmp, host /tmp sibling stays hidden
        run_case("sub_under_tmp", &mare_home, None, &sub_canon, "TMPDIR_SUB_OK");
        assert_eq!(std::fs::read_to_string(sub_canon.join("child.txt")).unwrap(), "sub-ok\n");

        // 3. Nonexistent TMPDIR under /tmp: materialized via --dir inside private --tmpfs /tmp
        run_case("missing_under_tmp", &mare_home, None, &missing_under_tmp, "TMPDIR_MISSING_OK");
        assert!(!missing_dir_base.exists(), "ephemeral /tmp TMPDIR must not leak onto host");

        // 4. exclude_tmpdir_env_var = true omits external TMPDIR bind
        run_case("exclude_tmpdir", &mare_home, None, &ext_tmp, "TMPDIR_EXCLUDE_OK");
        assert!(!ext_tmp.join("blocked.txt").exists());

        // 5. TMPDIR wrapping a shared parent holding both MARE_HOME and workspace: TMPDIR bind and
        // ancestor parent ro-bind precede workspace bind so workspace remains writable while parent stays locked.
        let shared_parent = ext_tmp.join("shared-parent");
        let nested_mare_home = shared_parent.join("mare-home");
        let nested_ws = shared_parent.join("ws");
        std::fs::create_dir_all(&nested_mare_home).unwrap();
        std::fs::create_dir_all(&nested_ws).unwrap();
        run_case("ancestor_tmpdir", &nested_mare_home, Some(&nested_ws), &ext_tmp, "TMPDIR_ANCESTOR_OK");
        assert_eq!(std::fs::read_to_string(nested_ws.join("child.txt")).unwrap(), "ws-ok\n");
        assert_eq!(std::fs::read_to_string(ext_tmp.join("sibling.txt")).unwrap(), "tmp-ok\n");
        return;
    };

    let ws_dir = PathBuf::from(std::env::var_os(CHILD_WS).unwrap());
    let host_marker = std::env::var(CHILD_MARKER_FILE).unwrap();
    let tmpdir_env = std::env::var("TMPDIR").unwrap();
    let mut p = ws(&ws_dir, &[]);
    if mode == "exclude_tmpdir" {
        p.exclude_tmpdir_env_var = true;
    }
    let args = p.bwrap_args(&ws_dir);
    let tmpfs_pos = args.windows(2).position(|w| w == ["--tmpfs", "/tmp"]).expect("private --tmpfs /tmp must stay");

    let run_sh = |pol: Policy, script: &str| -> std::process::Output {
        let prep = Prepared::from_policy(pol, &ws_dir).unwrap();
        let w = prep.wrap("/bin/sh", &["-c".into(), script.to_string()]);
        let mut cmd = std::process::Command::new(&w.prog);
        cmd.args(&w.args);
        for (k, v) in &w.env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    };

    match mode.as_str() {
        "ext" => {
            let bind_pos =
                args.windows(3).position(|w| w == ["--bind", tmpdir_env.as_str(), tmpdir_env.as_str()]).unwrap();
            assert!(tmpfs_pos < bind_pos, "{args:?}");
            let script = format!(
                "test ! -e '{host_marker}' && printf 'ext-ok\n' > \"$TMPDIR/child.txt\" && printf 'ephem\n' > /tmp/mare-772-child-only"
            );
            let out = run_sh(p, &script);
            assert!(out.status.success(), "{out:?}");
            println!("TMPDIR_EXT_OK");
        }
        "sub_under_tmp" => {
            let bind_pos =
                args.windows(3).position(|w| w == ["--bind", tmpdir_env.as_str(), tmpdir_env.as_str()]).unwrap();
            assert!(tmpfs_pos < bind_pos, "under-/tmp TMPDIR bind must follow --tmpfs /tmp: {args:?}");
            let script = format!("test ! -e '{host_marker}' && printf 'sub-ok\n' > \"$TMPDIR/child.txt\"");
            let out = run_sh(p, &script);
            assert!(out.status.success(), "{out:?}");
            println!("TMPDIR_SUB_OK");
        }
        "missing_under_tmp" => {
            let dir_pos = args.windows(2).position(|w| w == ["--dir", tmpdir_env.as_str()]).unwrap();
            assert!(tmpfs_pos < dir_pos, "--dir for missing /tmp TMPDIR must follow --tmpfs /tmp: {args:?}");
            let script = format!(
                "test ! -e '{host_marker}' && test -d \"$TMPDIR\" && printf 'missing-ok\n' > \"$TMPDIR/ephemeral.txt\" && grep -q 'missing-ok' \"$TMPDIR/ephemeral.txt\""
            );
            let out = run_sh(p, &script);
            assert!(out.status.success(), "{out:?}");
            println!("TMPDIR_MISSING_OK");
        }
        "exclude_tmpdir" => {
            assert!(
                !args.windows(3).any(|w| w == ["--bind", tmpdir_env.as_str(), tmpdir_env.as_str()]),
                "exclude_tmpdir_env_var=true must omit TMPDIR bind: {args:?}"
            );
            let out = run_sh(p, "if printf 'nope\n' > \"$TMPDIR/blocked.txt\" 2>/dev/null; then exit 1; fi");
            assert!(out.status.success(), "{out:?}");
            println!("TMPDIR_EXCLUDE_OK");
        }
        "ancestor_tmpdir" => {
            let shared_parent = ws_dir.parent().unwrap().to_string_lossy().into_owned();
            let ws_str = ws_dir.to_string_lossy().into_owned();
            let mare_home_str = std::env::var("MARE_HOME").unwrap();
            let tmpdir_bind_pos =
                args.windows(3).position(|w| w == ["--bind", tmpdir_env.as_str(), tmpdir_env.as_str()]).unwrap();
            let parent_ro_pos = args
                .windows(3)
                .position(|w| w == ["--ro-bind", shared_parent.as_str(), shared_parent.as_str()])
                .unwrap();
            let ws_bind_pos = args.windows(3).position(|w| w == ["--bind", ws_str.as_str(), ws_str.as_str()]).unwrap();
            assert!(
                tmpfs_pos < tmpdir_bind_pos && tmpdir_bind_pos < parent_ro_pos && parent_ro_pos < ws_bind_pos,
                "expected --tmpfs /tmp < --bind TMPDIR < --ro-bind shared_parent < --bind ws: {args:?}"
            );
            let script = format!(
                "set -e; \
                 printf 'ws-ok\\n' > '{ws_str}/child.txt'; \
                 printf 'tmp-ok\\n' > \"$TMPDIR/sibling.txt\"; \
                 test -d '{mare_home_str}/state'; \
                 if touch '{shared_parent}/locked.txt' 2>/dev/null; then exit 1; fi; \
                 if mv '{mare_home_str}/state' '{mare_home_str}/state.old' 2>/dev/null; then exit 1; fi"
            );
            let out = run_sh(p, &script);
            assert!(out.status.success(), "{out:?}");
            println!("TMPDIR_ANCESTOR_OK");
        }
        other => panic!("unexpected mode: {other}"),
    }
}
