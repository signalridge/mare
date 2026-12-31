use super::*;

/// b7b M8-CG #7: an unconfirmed stop must not drop the tree's registration, or the host's
/// shutdown would no longer see a process group that is still alive.
#[tokio::test]
async fn an_unconfirmed_stop_keeps_the_tree_registered_for_shutdown() {
    use std::os::unix::process::CommandExt;
    let lua = Lua::new();
    let owner = Owner::of(&lua);
    let mut cmd = std::process::Command::new("sleep");
    cmd.arg("30").process_group(0);
    let mut child = cmd.spawn().unwrap();
    let pid = child.id();
    let tree = Tree::new(Some(pid), Some(owner.clone()));
    tree.settle(false);
    assert!(owner.0.lock().unwrap().contains_key(&pid), "a live tree whose stop was not confirmed stays registered");
    let unconfirmed = end_all_graceful(&lua).await;
    assert!(unconfirmed.is_empty(), "shutdown stopped it: {unconfirmed:?}");
    let _ = child.wait();
    assert!(!platform::tree_alive(Some(pid)), "the lingering tree was ended by shutdown");
    assert!(
        !owner.0.lock().unwrap().contains_key(&pid),
        "confirmed-stopped tree must be removed from owner registry by end_all_graceful"
    );
    assert!(
        LIVE.lock().unwrap().as_ref().is_none_or(|map| !map.contains_key(&pid)),
        "confirmed-stopped tree must be removed from global LIVE set by end_all_graceful"
    );
}

#[test]
fn admission_registers_on_success_and_rejects_after_stopping() {
    let live: Mutex<Option<HashMap<u32, LiveEntry>>> = Mutex::new(None);
    let stopping = AtomicBool::new(false);

    let admitted = admit_into(&live, &stopping, || Ok(("child", Some(4242)))).unwrap();
    assert_eq!(admitted, "child");
    assert!(live.lock().unwrap().as_ref().is_some_and(|map| map.contains_key(&4242)));

    let err = admit_into::<()>(&live, &stopping, || Err(std::io::Error::other("adopt failed"))).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Other);
    assert_eq!(live.lock().unwrap().as_ref().map(HashMap::len), Some(1));

    stopping.store(true, Ordering::SeqCst);
    let stopped = admit_into::<()>(&live, &stopping, || unreachable!("spawn must not run after stop")).unwrap_err();
    assert_eq!(stopped.kind(), std::io::ErrorKind::Interrupted);
}

#[test]
fn tree_drop_removes_early_registration_on_setup_error() {
    let pid = 999_999_u32;
    {
        let _tree = Tree::new(Some(pid), None);
        assert!(LIVE.lock().unwrap().as_ref().is_some_and(|map| map.contains_key(&pid)));
    }
    assert!(LIVE.lock().unwrap().as_ref().is_none_or(|map| !map.contains_key(&pid)));
}

#[tokio::test]
async fn dropping_a_live_owned_tree_keeps_it_registered_until_shutdown_confirms_exit() {
    use std::os::unix::process::CommandExt;
    let lua = Lua::new();
    let owner = Owner::of(&lua);
    let mut cmd = std::process::Command::new("sleep");
    cmd.arg("30").process_group(0);
    let mut child = cmd.spawn().unwrap();
    let pid = child.id();
    let tree = Tree::new(Some(pid), Some(owner.clone()));
    drop(tree);
    assert!(
        owner.0.lock().unwrap().contains_key(&pid),
        "dropping a live owned tree must leave it registered until end_all_graceful confirms exit"
    );
    let unconfirmed = end_all_graceful(&lua).await;
    assert!(unconfirmed.is_empty(), "shutdown must confirm exit of dropped tree: {unconfirmed:?}");
    let _ = child.wait();
    assert!(!platform::tree_alive(Some(pid)), "dropped tree must be ended by shutdown");
    assert!(
        !owner.0.lock().unwrap().contains_key(&pid),
        "end_all_graceful must unregister confirmed-stopped dropped tree"
    );
    assert!(
        LIVE.lock().unwrap().as_ref().is_none_or(|map| !map.contains_key(&pid)),
        "end_all_graceful must remove confirmed-stopped dropped tree from LIVE"
    );
}

#[tokio::test]
async fn dropping_a_live_owned_tree_unregisters_after_exit_without_shutdown() {
    use std::os::unix::process::CommandExt;
    let lua = Lua::new();
    let owner = Owner::of(&lua);
    let mut cmd = std::process::Command::new("sleep");
    cmd.arg("30").process_group(0);
    let mut child = cmd.spawn().unwrap();
    let pid = child.id();
    let tree = Tree::new(Some(pid), Some(owner.clone()));
    drop(tree);
    assert!(
        owner.0.lock().unwrap().contains_key(&pid),
        "live dropped tree must stay registered while the OS finishes killing it"
    );
    let _ = child.wait();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while owner.0.lock().unwrap().contains_key(&pid)
        || LIVE.lock().unwrap().as_ref().is_some_and(|map| map.contains_key(&pid))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "dropped tree pid {pid} remained in Owner or LIVE after exit without shutdown"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn runtime_shutdown_while_dropped_tree_wait_is_pending_terminates_cleanly() {
    use std::os::unix::process::CommandExt;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let mut cmd = std::process::Command::new("sleep");
    cmd.arg("30").process_group(0);
    let mut child = cmd.spawn().unwrap();
    let pid = child.id();
    let lua = Lua::new();
    let owner = Owner::of(&lua);
    rt.block_on(async {
        let tree = Tree::new(Some(pid), Some(owner.clone()));
        drop(tree);
        assert!(
            owner.0.lock().unwrap().contains_key(&pid),
            "dropped live tree must be handed to the background wait task"
        );
    });
    drop(rt);
    let _ = child.wait();
    assert!(!platform::tree_alive(Some(pid)), "dropped tree must not survive runtime shutdown");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn end_all_graceful_kills_other_pgrp_in_session_after_leader_exits() {
    use std::os::unix::process::CommandExt;

    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("child.pid");
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c")
        .arg(
            r#"python3 -c 'import os, signal, sys, time; os.setpgid(0, 0); signal.signal(signal.SIGTERM, signal.SIG_IGN); f = open(sys.argv[1], "w"); f.write(f"{os.getpid()}\n"); f.close(); time.sleep(30)' "$1" &"#,
        )
        .arg("_")
        .arg(&pid_file);
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut leader = cmd.spawn().unwrap();
    let leader_pid = leader.id();
    let lua = Lua::new();
    Owner::of(&lua).set(leader_pid, true);
    let _ = leader.wait().unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let child_pid: u32 = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && text.ends_with('\n')
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(std::time::Instant::now() < deadline, "timed out waiting for child pid");
        // sleep-ok: poll interval while the child writes its pid file; bounded by `deadline`
        std::thread::sleep(Duration::from_millis(10));
    };

    struct KillOnDrop(i32);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            unsafe {
                libc::kill(self.0, libc::SIGKILL);
            }
        }
    }
    let _guard = KillOnDrop(child_pid as i32);

    // Ensure child is alive in the same session (leader_pid) but a different process group.
    assert_eq!(unsafe { libc::kill(child_pid as i32, 0) }, 0);
    let child_pgid = unsafe { libc::getpgid(child_pid as i32) };
    let child_sid = unsafe { libc::getsid(child_pid as i32) };
    assert_eq!(child_sid, leader_pid as i32);
    assert_ne!(child_pgid, leader_pid as i32);

    let unconfirmed = end_all_graceful(&lua).await;
    assert!(unconfirmed.is_empty(), "expected clean shutdown, got unconfirmed: {unconfirmed:?}");
    assert_ne!(
        unsafe { libc::kill(child_pid as i32, 0) },
        0,
        "job in another process group of the PTY session survived shutdown"
    );
}

#[test]
fn end_all_is_safe_without_owner_and_kills_owned_live_tree() {
    let empty = Lua::new();
    end_all(&empty);

    let mut cmd = std::process::Command::new("sh");
    cmd.args(["-c", "sleep 30"]);
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().unwrap();
    let pid = child.id();

    let lua = Lua::new();
    Owner::of(&lua).set(pid, true);
    end_all(&lua);
    let _ = child.wait();
    assert!(!platform::tree_alive(Some(pid)));
}

struct ResponsiveChild {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout: std::io::BufReader<std::process::ChildStdout>,
}
impl ResponsiveChild {
    fn spawn() -> Self {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "echo READY; while IFS= read -r line; do echo \"ACK:$line\"; done"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .process_group(0);
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "READY");
        Self { child, stdin, stdout }
    }
    fn pid(&self) -> u32 {
        self.child.id()
    }
    fn assert_alive_and_responsive(&mut self, msg: &str) {
        use std::io::{BufRead, Write};
        assert!(self.child.try_wait().unwrap().is_none(), "{msg}: child exited");
        writeln!(self.stdin, "PING").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "ACK:PING", "{msg}: child did not respond");
    }
}
impl Drop for ResponsiveChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn mismatched_start_time_does_not_poll_or_signal_unrelated_process() {
    let mut unrelated = ResponsiveChild::spawn();
    let pid = unrelated.pid();

    let actual_start = crate::peers::start_time(pid).expect("responsive child start_time");
    let stale = TreeIdentity::with_start_time_for_test(pid, Some(actual_start.wrapping_add(1)));

    let lua = Lua::new();
    let owner = Owner::of(&lua);
    let tree = Tree::from_identity(Some(stale), Some(owner));
    assert!(!tree.is_alive(), "recycled PID with mismatched start_time must not appear alive");
    end_all(&lua);
    unrelated.assert_alive_and_responsive("end_all must not signal unrelated process");
    let unconfirmed = end_all_graceful(&lua).await;
    assert!(unconfirmed.is_empty(), "end_all_graceful must treat recycled PID as gone: {unconfirmed:?}");
    unrelated.assert_alive_and_responsive("end_all_graceful must not signal unrelated process");
    drop(tree);
    unrelated.assert_alive_and_responsive("Tree::drop must not signal unrelated process");

    // Unknown identity (neither pidfd nor start_time) must also never poll/signal a PID.
    let unknown = TreeIdentity::with_start_time_for_test(pid, None);
    assert_eq!(unknown.identity_status(), IdentityStatus::Unknown);
    let tree_unknown = Tree::from_identity(Some(unknown), None);
    assert!(!tree_unknown.is_alive());
    tree_unknown.signal(Signal::Kill);
    drop(tree_unknown);
    unrelated.assert_alive_and_responsive("Unknown identity must not signal unrelated process");
}

#[cfg(target_os = "linux")]
#[test]
fn exited_pidfd_with_same_start_time_blocks_recycled_pid_signaling() {
    use std::os::unix::process::CommandExt;
    let mut exited_cmd = std::process::Command::new("true");
    exited_cmd.process_group(0);
    let mut exited_child = exited_cmd.spawn().unwrap();
    let exited_pidfd = open_pidfd(exited_child.id()).expect("pidfd_open");
    let _ = exited_child.wait();

    let mut unrelated = ResponsiveChild::spawn();
    let pid = unrelated.pid();

    let actual_start = crate::peers::start_time(pid).expect("responsive child start_time");
    let stale = TreeIdentity::with_parts_for_test(pid, Some(actual_start), Some(exited_pidfd));
    let tree = Tree::from_identity(Some(stale), None);
    assert!(!tree.is_alive(), "exited pidfd + live PID must be recognized as recycled PID");
    tree.signal(Signal::Kill);
    drop(tree);
    unrelated.assert_alive_and_responsive("exited pidfd must block signaling unrelated process");
}

#[tokio::test]
async fn surviving_descendant_remains_pollable_and_killable_after_root_reap() {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("descendant.pid");
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c").arg(r#"sleep 30 & echo $! > "$1""#).arg("_").arg(&pid_file).stdout(std::process::Stdio::piped());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut leader = cmd.spawn().unwrap();
    let mut stdout = leader.stdout.take().unwrap();
    let leader_pid = leader.id();
    let tree = Tree::new(Some(leader_pid), None);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let child_pid: u32 = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(std::time::Instant::now() < deadline, "timed out waiting for descendant pid");
        std::thread::sleep(Duration::from_millis(10));
    };
    let _ = leader.wait().unwrap();

    assert!(tree.is_alive(), "surviving original descendant must keep Tree alive after root reap");
    drop(tree);

    // Descendant inherited stdout; EOF proves the descendant itself actually terminated and closed its fd.
    let (eof_tx, eof_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = eof_tx.send(());
    });
    let closed = eof_rx.recv_timeout(Duration::from_secs(5)).is_ok();
    if !closed {
        unsafe { libc::kill(child_pid as i32, libc::SIGKILL) };
    }
    assert!(closed, "Tree::drop must terminate surviving original descendants and close their stdout");
}

#[cfg(target_os = "linux")]
#[test]
fn matches_identity_rejects_same_start_time_reuse_in_live_and_owner() {
    let mut exited = std::process::Command::new("sh").arg("-c").arg("exit 0").spawn().unwrap();
    let pid = exited.id();
    let _ = exited.wait().unwrap();

    let live_proc = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _guard = KillOnDrop(live_proc);
    let live_pid = _guard.0.id();
    let live_pidfd = TreeIdentity::capture(live_pid).pidfd.expect("linux pidfd");

    let id_old = TreeIdentity::with_parts_for_test(pid, Some(12345), None);
    let id_new = TreeIdentity::with_parts_for_test(pid, Some(12345), Some(live_pidfd));

    assert!(id_old.matches_identity(&id_old), "cloned TreeIdentity must match itself");
    assert!(id_new.matches_identity(&id_new), "cloned TreeIdentity with pidfd must match itself");
    assert!(!id_new.matches_identity(&id_old), "different captures with equal (pid, start_time) must not match");
    assert!(!id_old.matches_identity(&id_new), "older identity without pidfd must not match newer pidfd identity");

    let owner = Owner::default();
    let tree_old = Tree::from_identity(Some(id_old), Some(owner.clone()));
    let tree_new = Tree::from_identity(Some(id_new), Some(owner.clone()));
    assert!(live_snapshot().contains(&pid));
    assert!(!owner.is_empty());

    drop(tree_old);
    assert!(
        live_snapshot().contains(&pid),
        "dropping old Tree must not remove newer live identity at same (pid, start_time) from LIVE"
    );
    assert!(
        !owner.is_empty(),
        "dropping old Tree must not remove newer live identity at same (pid, start_time) from Owner"
    );

    drop(tree_new);
    assert!(!live_snapshot().contains(&pid));
    assert!(owner.is_empty());
}

#[test]
fn matches_identity_rejects_distinct_captures_without_pidfd() {
    let mut exited = std::process::Command::new("sh").arg("-c").arg("exit 0").spawn().unwrap();
    let pid = exited.id();
    let _ = exited.wait().unwrap();

    let cap_a = TreeIdentity::with_start_time_for_test(pid, Some(12345));
    let cap_b = TreeIdentity::with_start_time_for_test(pid, Some(12345));
    assert!(cap_a.matches_identity(&cap_a));
    assert!(!cap_a.matches_identity(&cap_b));
    assert!(!cap_b.matches_identity(&cap_a));
}

#[test]
fn identity_for_registered_pid_keeps_unowned_root_gone_entry() {
    let mut exited = std::process::Command::new("sh").arg("-c").arg("exit 0").spawn().unwrap();
    let pid = exited.id();
    let _ = exited.wait().unwrap();

    // Simulate an unowned LIVE entry created during spawn_registered whose root exited and
    // was reaped (so TreeIdentity::capture(pid) would yield start_time=None / Unknown) before
    // Tree::new calls identity_for_registered_pid.
    let registered = TreeIdentity::with_start_time_for_test(pid, Some(12345));
    assert_eq!(registered.identity_status(), IdentityStatus::RootGone);
    {
        let mut g = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        g.get_or_insert_with(HashMap::new).insert(pid, LiveEntry { id: registered.clone(), owners: 0 });
    }
    let got = identity_for_registered_pid(pid);
    unregister_if_unowned(Some(&registered));

    assert!(
        got.matches_identity(&registered),
        "must reuse unowned RootGone identity captured at spawn instead of dropping to Unknown"
    );
    assert_eq!(got.identity_status(), IdentityStatus::RootGone);
}
