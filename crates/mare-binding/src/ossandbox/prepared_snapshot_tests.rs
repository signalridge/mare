use super::*;

#[test]
fn registry_failure_is_checked_only_when_synthetic_protection_is_needed() {
    if backend() != Backend::Bwrap {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    super::super::bwrap_guard::FAIL_REGISTRY.with(|f| f.set(true));
    let readonly =
        Policy::build(Level::ReadOnly, dir.path(), &crate::ossandbox::SandboxSpec::network_only(true)).unwrap();
    assert!(Prepared::from_policy(readonly, dir.path()).is_ok(), "read-only does not need the registry");
    let workspace =
        Policy::build(Level::WorkspaceWrite, dir.path(), &crate::ossandbox::SandboxSpec::network_only(true)).unwrap();
    assert!(
        Prepared::from_policy(workspace.clone(), dir.path()).err().unwrap().to_string().contains("fs_protect"),
        "a direct policy without an accepted capability remains strict"
    );
    let mut workspace = workspace;
    workspace.accept_partial.push(Cap::FsProtect);
    let prepared = Prepared::from_policy(workspace, dir.path()).unwrap();
    let lua = Lua::new();
    assert_eq!(prepared.report(&lua).unwrap().get::<String>("enforcement").unwrap(), "partial");
    assert!(prepared.bwrap_protection.masks.is_empty());
    for metadata in [".mare", ".agents"] {
        std::fs::create_dir(dir.path().join(metadata)).unwrap();
    }
    let existing =
        Policy::build(Level::WorkspaceWrite, dir.path(), &crate::ossandbox::SandboxSpec::network_only(true)).unwrap();
    let existing = Prepared::from_policy(existing, dir.path()).expect("existing paths need no synthetic registry");
    assert_eq!(existing.report(&lua).unwrap().get::<String>("enforcement").unwrap(), "full");
    super::super::bwrap_guard::FAIL_REGISTRY.with(|f| f.set(false));
}

#[test]
fn unavailable_lifecycle_inspection_reports_partial() {
    if backend() != Backend::Bwrap {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let policy =
        Policy::build(Level::WorkspaceWrite, dir.path(), &crate::ossandbox::SandboxSpec::network_only(true)).unwrap();
    super::super::bwrap_guard::FAIL_PROC_INSPECTION.with(|f| f.set(true));
    assert!(policy.missing(Backend::Bwrap).contains(&Cap::FsProtect), "status must report the lifecycle gap");
    assert!(
        Prepared::from_policy(policy.clone(), dir.path()).err().unwrap().to_string().contains("fs_protect"),
        "a direct policy without an accepted capability remains strict"
    );
    let mut accepted = policy;
    accepted.accept_partial.push(Cap::FsProtect);
    let prepared = Prepared::from_policy(accepted, dir.path()).unwrap();
    let lua = Lua::new();
    assert_eq!(prepared.report(&lua).unwrap().get::<String>("enforcement").unwrap(), "partial");
    super::super::bwrap_guard::FAIL_PROC_INSPECTION.with(|f| f.set(false));
}

/// Ceiling for an "eventually" wait: it only catches a hang. Release latency is not what
/// these tests check, and on a loaded host one legacy /proc group observation alone can take
/// seconds (bwrap_guard/mod.rs `group_has_live_processes`).
const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(60);

#[tokio::test]
async fn monitor_faults_do_not_leak_or_leave_a_running_child() {
    use crate::platform::{self, ProcessBackend};
    if backend() != Backend::Bwrap {
        return;
    }
    let mut workspaces = Vec::new();
    for fault in [1, 2, 3, 4] {
        let dir = tempfile::tempdir().unwrap();
        let policy =
            Policy::build(Level::WorkspaceWrite, dir.path(), &crate::ossandbox::SandboxSpec::network_only(true))
                .unwrap();
        let prepared = Prepared::from_policy(policy, dir.path()).unwrap();
        let wrapped = prepared.wrap_monitored("sh", &["-c".into(), "sleep 1; touch continued".into()]);
        MONITOR_FAULT.with(|f| f.set(fault));
        let started = prepared.start_monitor();
        if fault == 1 {
            assert!(started.is_err());
        } else {
            let monitor = started.unwrap().unwrap();
            let mut cmd = tokio::process::Command::new(wrapped.prog);
            cmd.args(wrapped.args).kill_on_drop(true);
            if let Some(fds) = wrapped.lifecycle_fds {
                unsafe {
                    cmd.pre_exec(move || super::super::bwrap_lifecycle::inherit(fds));
                }
            }
            <platform::Process as ProcessBackend>::isolate(&mut cmd);
            let mut child = platform::spawn(&mut cmd).unwrap();
            let tree_id = child.id().map(crate::trees::identity_for_registered_pid);
            let result = crate::proc::attach_monitor(Some(monitor), &mut child, tree_id.as_ref());
            if fault == 3 {
                let monitor = result.expect("old-kernel /proc fallback must work").expect("monitored call");
                crate::platform::signal_tree(child.id(), crate::platform::Signal::Kill);
                child.start_kill().unwrap();
                child.wait().await.unwrap();
                // `finished` fires only after the lease owner dropped the leases: an event, not
                // a clock (the release itself waits for a clean /proc group observation).
                tokio::time::timeout(HANG_GUARD, monitor.finished()).await.expect("fault 3: monitor never finished");
            } else {
                assert!(result.is_err(), "monitor attach fault must be reported");
                assert!(child.try_wait().unwrap().is_some(), "failed child must be reaped before return");
            }
        }
        // Faults 2 and 4: the owner releases on its own thread after `after_kill`.
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        while dir.path().join(".mare").exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!dir.path().join(".mare").exists(), "fault {fault} leaked a target");
        workspaces.push((fault, dir));
    }
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    for (fault, dir) in workspaces {
        assert!(!dir.path().join("continued").exists(), "fault {fault} let the child continue after return");
    }
}

#[tokio::test]
async fn monitor_panic_retains_the_target_after_a_child_is_started() {
    use crate::platform::{self, ProcessBackend};
    if backend() != Backend::Bwrap || !super::super::bwrap_lifecycle::supported() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let policy =
        Policy::build(Level::WorkspaceWrite, dir.path(), &crate::ossandbox::SandboxSpec::network_only(true)).unwrap();
    let prepared = Prepared::from_policy(policy, dir.path()).unwrap();
    let wrapped = prepared.wrap_monitored("sh", &["-c".into(), "sleep 30".into()]);
    MONITOR_FAULT.with(|f| f.set(5));
    let monitor = prepared.start_monitor().unwrap().unwrap();
    let mut cmd = tokio::process::Command::new(wrapped.prog);
    cmd.args(wrapped.args).kill_on_drop(true);
    if let Some(fds) = wrapped.lifecycle_fds {
        unsafe {
            cmd.pre_exec(move || super::super::bwrap_lifecycle::inherit(fds));
        }
    }
    <platform::Process as ProcessBackend>::isolate(&mut cmd);
    let mut child = platform::spawn(&mut cmd).unwrap();
    let pid = child.id().expect("spawned monitored child pid");
    let tree_id = Some(crate::trees::identity_for_registered_pid(pid));
    assert!(crate::proc::attach_monitor(Some(monitor), &mut child, tree_id.as_ref()).is_err());
    assert!(
        !crate::trees::live_snapshot().contains(&pid),
        "failed attach_monitor without outer Tree must unregister LIVE entry for pid {pid}"
    );
    assert!(child.try_wait().unwrap().is_some(), "failed child must be reaped");
    drop(prepared);
    assert!(dir.path().join(".mare").is_dir(), "unknown monitor state must retain the target");
}

#[tokio::test]
async fn monitor_releases_the_target_when_spawn_never_started() {
    if backend() != Backend::Bwrap {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let policy =
        Policy::build(Level::WorkspaceWrite, dir.path(), &crate::ossandbox::SandboxSpec::network_only(true)).unwrap();
    let prepared = Prepared::from_policy(policy, dir.path()).unwrap();
    let _wrapped = prepared.wrap_monitored("true", &[]);
    let monitor = prepared.start_monitor().unwrap().unwrap();
    monitor.after_kill();
    tokio::time::timeout(std::time::Duration::from_secs(2), monitor.finished()).await.unwrap();
    assert!(!dir.path().join(".mare").exists(), "a failed spawn must release its target");
}

#[test]
fn changed_mount_target_is_rechecked_and_reported_consistently() {
    if backend() != Backend::Bwrap {
        return;
    }
    for accepted in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".agents")).unwrap();
        let path = dir.path().join(".mare");
        let old = dir.path().join("old-target");
        let destination = dir.path().join("destination");
        std::fs::create_dir(&destination).unwrap();
        let mut policy =
            Policy::build(Level::WorkspaceWrite, dir.path(), &crate::ossandbox::SandboxSpec::network_only(true))
                .unwrap();
        if accepted {
            policy.accept_partial.push(Cap::FsProtect);
        }
        BEFORE_PROTECTION_SNAPSHOT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                std::fs::rename(&path, &old).unwrap();
                std::os::unix::fs::symlink(&destination, &path).unwrap();
            }));
        });
        let result = Prepared::from_policy(policy, dir.path());
        if !accepted {
            assert!(result.err().unwrap().to_string().contains("fs_protect"));
            continue;
        }
        {
            let prepared = result.unwrap();
            let lua = Lua::new();
            let report = prepared.report(&lua).unwrap();
            assert_eq!(report.get::<String>("enforcement").unwrap(), "partial");
            let missing = report.get::<Table>("unavailable").unwrap();
            assert!(missing.sequence_values::<String>().any(|v| v.unwrap() == "fs_protect"));
            assert!(prepared.bwrap_protection.masks.is_empty());
            let wrapped = prepared.wrap_monitored("sh", &["-c".into(), "printf ok > ordinary".into()]);
            let monitor = prepared.start_monitor().unwrap().unwrap();
            let mut command = std::process::Command::new(wrapped.prog);
            command.args(wrapped.args);
            if let Some(fds) = wrapped.lifecycle_fds {
                use std::os::unix::process::CommandExt;
                unsafe {
                    command.pre_exec(move || super::super::bwrap_lifecycle::inherit(fds));
                }
            }
            let mut child = command.spawn().unwrap();
            monitor.attach(Some(child.id())).unwrap();
            assert!(child.wait().unwrap().success());
            assert_eq!(std::fs::read_to_string(dir.path().join("ordinary")).unwrap(), "ok");
            assert_eq!(prepared.report(&lua).unwrap().get::<String>("enforcement").unwrap(), "partial");
        }
    }
}
