use super::*;

fn state(dir: &Path) -> SetupState {
    let helper = dir.join("mare-sandbox.exe");
    std::fs::write(&helper, b"helper").unwrap();
    let a = |n: &str| Account { name: n.into(), sid: format!("S-1-5-21-1-2-3-{}", n.len()), password: "AAA=".into() };
    SetupState {
        version: SETUP_VERSION,
        offline: a(USER_OFFLINE),
        online: a(USER_ONLINE),
        group_sid: "S-1-5-21-9".into(),
        helper: helper.clone(),
        helper_sha256: sha256_file(&helper).unwrap(),
        deny_read: vec![dir.join(".ssh")],
        deny_read_user: Some(vec![]),
        canary: dir.join("canary.txt"),
        proxy_range: PROXY_PORT_RANGE,
        wfp_filters: 4,
    }
}

struct Mock {
    setup: Result<Option<SetupState>, String>,
    exe: Option<String>,
    run: Result<SelfTest, String>,
}
impl SelfTester for Mock {
    fn setup(&self) -> Result<Option<SetupState>, String> {
        self.setup.clone()
    }
    fn current_exe_sha256(&self) -> Option<String> {
        self.exe.clone()
    }
    fn run(&self, _: &SetupState) -> Result<SelfTest, String> {
        self.run.clone()
    }
}

fn all_pass() -> SelfTest {
    SelfTest {
        canary_read_denied: Check::Pass,
        outside_write_denied: Check::Pass,
        outside_port_blocked: Check::Pass,
        proxy_port_reachable: Check::Pass,
        sandbox_write_denied: Check::Pass,
    }
}

#[test]
fn setup_state_roundtrips() {
    let d = tempfile::tempdir().unwrap();
    let s = state(d.path());
    s.save(d.path()).unwrap();
    assert_eq!(SetupState::load(d.path()).unwrap(), Some(s.clone()));
    assert_eq!(s.account(true).name, USER_ONLINE);
    assert_eq!(s.account(false).name, USER_OFFLINE);
    assert_eq!(SetupState::load(&d.path().join("none")).unwrap(), None);
}

/// DENYREAD2 option B: only the user's own deny-read entries count, recorded apart from the
/// built-in defaults; a setup from before the split counts whatever isn't a default.
#[test]
fn only_user_deny_read_entries_count() {
    let d = tempfile::tempdir().unwrap();
    let home = Path::new("/home/u");
    let defaults = default_deny_read(home, None, None);
    let mut s = state(d.path());
    s.deny_read = vec![home.join(".ssh"), home.join(".aws")];
    s.deny_read_user = Some(vec![]);
    assert!(s.user_deny_read(&defaults).is_empty(), "defaults only");
    // a user entry, even one that is also a default, counts once recorded as the user's
    s.deny_read.push(PathBuf::from("/data/secret"));
    s.deny_read_user = Some(vec![home.join(".ssh"), PathBuf::from("/data/secret")]);
    assert_eq!(s.user_deny_read(&defaults).len(), 2);
    s.save(d.path()).unwrap();
    assert_eq!(SetupState::load(d.path()).unwrap().unwrap().deny_read_user, s.deny_read_user);
    // legacy file (no `deny_read_user`): non-defaults are the user's, compared case-insensitively
    let mut v = s.to_json();
    v.as_object_mut().unwrap().remove("deny_read_user");
    let mut legacy = SetupState::from_json(&v).unwrap();
    assert_eq!(legacy.deny_read_user, None);
    assert_eq!(legacy.user_deny_read(&defaults), vec![PathBuf::from("/data/secret")]);
    legacy.deny_read = vec![PathBuf::from("/HOME/u/.SSH")];
    assert!(legacy.user_deny_read(&defaults).is_empty());
}

#[test]
fn gate_requires_a_passing_self_test() {
    let d = tempfile::tempdir().unwrap();
    let s = state(d.path());
    let sha = s.helper_sha256.clone();
    let mk = |setup, exe: Option<&str>, run| Mock { setup, exe: exe.map(str::to_string), run };

    // nothing installed: default tier, no complaint
    assert_eq!(evaluate(&mk(Ok(None), None, Ok(all_pass()))), Gate::NotConfigured);
    // everything passes: full
    assert!(matches!(evaluate(&mk(Ok(Some(s.clone())), Some(&sha), Ok(all_pass()))), Gate::Full(_)));
    // one failing check: fallback naming it — never full on setup files alone
    let mut r = all_pass();
    r.outside_port_blocked = Check::Fail("connected".into());
    match evaluate(&mk(Ok(Some(s.clone())), Some(&sha), Ok(r))) {
        Gate::Fallback(why) => assert!(why.contains("loopback port outside the proxy range"), "{why}"),
        g => panic!("{g:?}"),
    }
    // the account could write the sandbox directory or the helper: never full
    let mut r = all_pass();
    r.sandbox_write_denied = Check::Fail(r"created C:\ProgramData\mare\sandbox\x".into());
    match evaluate(&mk(Ok(Some(s.clone())), Some(&sha), Ok(r))) {
        Gate::Fallback(why) => assert!(why.contains("sandbox directory or helper"), "{why}"),
        g => panic!("{g:?}"),
    }
    // the self-test can't run (logon failure…): fallback
    assert!(matches!(evaluate(&mk(Ok(Some(s.clone())), Some(&sha), Err("logon".into()))), Gate::Fallback(_)));
    // mare updated since setup: fallback before any self-test
    match evaluate(&mk(Ok(Some(s.clone())), Some("other"), Ok(all_pass()))) {
        Gate::Fallback(why) => assert!(why.contains("updated"), "{why}"),
        g => panic!("{g:?}"),
    }
    // no WFP filters installed: network uncontrolled, so never full
    let mut nw = s.clone();
    nw.wfp_filters = 0;
    assert!(matches!(evaluate(&mk(Ok(Some(nw)), Some(&sha), Ok(all_pass()))), Gate::Fallback(_)));
    // unreadable setup / old version: fallback
    assert!(matches!(evaluate(&mk(Err("bad json".into()), None, Ok(all_pass()))), Gate::Fallback(_)));
    let mut old = s;
    old.version = 0;
    assert!(matches!(evaluate(&mk(Ok(Some(old)), Some(&sha), Ok(all_pass()))), Gate::Fallback(_)));
}

#[test]
fn selftest_output_parses() {
    let v = json!({
        "canary_read_denied": { "ok": true, "detail": "access denied" },
        "outside_write_denied": { "ok": false, "detail": "wrote outside" },
        "outside_port_blocked": { "ok": true },
        "proxy_port_reachable": { "ok": true },
        "sandbox_write_denied": { "ok": true },
    });
    let t = SelfTest::from_json(&v).unwrap();
    assert_eq!(t.outside_write_denied, Check::Fail("wrote outside".into()));
    assert!(SelfTest::from_json(&json!({})).is_err());
    // output without the sandbox-write check (an older helper) is not a pass
    let mut old = v.clone();
    old.as_object_mut().unwrap().remove("sandbox_write_denied");
    assert!(SelfTest::from_json(&old).is_err());
}

#[test]
fn selftest_detects_an_unconfined_run() {
    // run unconfined (as here): every confinement check must fail, the reachable one pass
    let d = tempfile::tempdir().unwrap();
    let canary = d.path().join("canary");
    std::fs::write(&canary, b"secret").unwrap();
    let open = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = open.local_addr().unwrap().port().to_string();
    let sandbox = d.path().join("sandbox");
    std::fs::create_dir_all(sandbox.join("bin")).unwrap();
    let helper = sandbox.join("bin").join("mare-sandbox.exe");
    std::fs::write(&helper, b"helper").unwrap();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let args = [s(&canary), s(&d.path().join("out")), port.clone(), port, s(&sandbox), s(&helper)];
    let t = SelfTest::from_json(&selftest_checks(&args).unwrap()).unwrap();
    assert!(matches!(t.canary_read_denied, Check::Fail(_)));
    assert!(matches!(t.outside_write_denied, Check::Fail(_)));
    assert!(matches!(t.outside_port_blocked, Check::Fail(_)));
    assert_eq!(t.proxy_port_reachable, Check::Pass);
    match &t.sandbox_write_denied {
        Check::Fail(d) => assert!(d.contains("created") && d.contains("opened"), "{d}"),
        c => panic!("{c:?}"),
    }
    assert_eq!(std::fs::read(&helper).unwrap(), b"helper", "the probe never changes the helper");
    assert_eq!(std::fs::read_dir(&sandbox).unwrap().count(), 1, "probe files are removed");
    assert_eq!(std::fs::read_dir(sandbox.join("bin")).unwrap().count(), 1, "probe files are removed");
    assert_eq!(selftest_main(&args[..4]), 2, "the old four-argument form is refused");
}

#[test]
fn lock_allows_only_system_and_administrators_to_write() {
    let ace = |t: u8, m: u32, s: &str| (t, m, s.to_string());
    let read = 0x0012_0089 | 0x0012_00A0;
    let locked = [ace(0, 0x001F_01FF, "S-1-5-18"), ace(0, 0x001F_01FF, "S-1-5-32-544"), ace(0, read, "S-1-5-32-545")];
    assert!(lock_violations(true, &locked).is_empty());
    // ProgramData's inherited "Users may create files" ACE, or any write bit for another SID
    let mut open = locked.to_vec();
    open.push(ace(0, 0x0002 | 0x0004, "S-1-5-32-545"));
    open.push(ace(0, 0x0004_0000, "S-1-5-21-1-2-3-1001"));
    let v = lock_violations(true, &open);
    assert_eq!(v.len(), 2, "{v:?}");
    assert!(v[0].starts_with("S-1-5-32-545") && v[1].starts_with("S-1-5-21-1-2-3-1001"), "{v:?}");
    // deny ACEs never open anything; an inheriting DACL is a violation of its own
    assert!(lock_violations(true, &[ace(1, 0x001F_01FF, "S-1-1-0")]).is_empty());
    assert_eq!(lock_violations(false, &locked).len(), 1);
}

#[test]
fn selftest_workspace_sits_beside_the_sandbox_directory() {
    let d = Path::new("/ProgramData/mare/sandbox");
    assert_eq!(selftest_workspace(d), Path::new("/ProgramData/mare/sandbox-selftest"));
}

#[test]
fn deny_list_merges_and_dedups() {
    let home = Path::new("/home/u");
    let d = default_deny_read(home, Some(Path::new("/l")), Some(Path::new("/r")));
    assert!(d.contains(&home.join(".ssh")));
    let extra = vec![PathBuf::from("/home/u/.SSH"), PathBuf::from("/data/secret")];
    let l = deny_read_list(d.clone(), &extra, true);
    assert_eq!(l.len(), d.len() + 1, "case-insensitive duplicate dropped");
    assert_eq!(deny_read_list(d, &extra, false), extra);
    assert!(in_proxy_range(PROXY_PORT_RANGE.0) && !in_proxy_range(PROXY_PORT_RANGE.1 + 1));
}

#[test]
fn group_grant_ledger_coordinates_across_processes_downgrades_masks_and_prunes_dead_owners() {
    use crate::winsandbox::grants::ProcessOwner;
    const READ: u32 = 0x0012_00A9;
    const WRITE_ONLY: u32 = 0x0011_0156;
    const MODIFY: u32 = READ | WRITE_ONLY;

    let proc_a = ProcessOwner { pid: 101, start_time: Some(1) };
    let proc_b = ProcessOwner { pid: 202, start_time: Some(2) };
    let proc_c = ProcessOwner { pid: 303, start_time: Some(3) };
    let live =
        std::cell::RefCell::new(std::collections::HashSet::from([proc_a.clone(), proc_b.clone(), proc_c.clone()]));
    let is_live = |o: &ProcessOwner| live.borrow().contains(o);

    let mut ledger = GroupGrantLedger::default();
    // Process A acquires MODIFY_MASK.
    assert_eq!(
        ledger.acquire("a1".into(), proc_a.clone(), "sid".into(), MODIFY, is_live),
        GroupAcquireOutcome { was_empty_for_sid: true, set_mask: Some(MODIFY) }
    );
    // Concurrent Process B acquires READ_MASK on same path: must NOT overwrite A's broader MODIFY_MASK.
    assert_eq!(
        ledger.acquire("b1".into(), proc_b.clone(), "sid".into(), READ, is_live),
        GroupAcquireOutcome { was_empty_for_sid: false, set_mask: None }
    );
    // Process B exits while A is alive: must NOT revoke A's ACE.
    assert_eq!(ledger.release("b1", "sid", is_live), None);

    // Process B acquires READ again, then Process A exits -> ACE must downgrade to READ (not revoke!).
    assert_eq!(
        ledger.acquire("b2".into(), proc_b.clone(), "sid".into(), READ, is_live),
        GroupAcquireOutcome { was_empty_for_sid: false, set_mask: None }
    );
    assert_eq!(ledger.release("a1", "sid", is_live), Some(GrantTransition::SetMask(READ)));

    // Process C acquires WRITE_ONLY -> widens effective union back to MODIFY.
    assert_eq!(
        ledger.acquire("c1".into(), proc_c.clone(), "sid".into(), WRITE_ONLY, is_live),
        GroupAcquireOutcome { was_empty_for_sid: false, set_mask: Some(MODIFY) }
    );
    // Process B releases READ while C stays live -> downgrades ACE to WRITE_ONLY.
    assert_eq!(ledger.release("b2", "sid", is_live), Some(GrantTransition::SetMask(WRITE_ONLY)));

    // Simulate Process C crashing and a fresh Process A re-acquiring READ:
    // stale C entry must be pruned and ACE tightened to READ.
    live.borrow_mut().remove(&proc_c);
    assert_eq!(
        ledger.acquire("a2".into(), proc_a.clone(), "sid".into(), READ, is_live),
        GroupAcquireOutcome { was_empty_for_sid: true, set_mask: Some(READ) }
    );

    // Process A releases final live lease -> revokes ACE completely.
    assert_eq!(ledger.release("a2", "sid", is_live), Some(GrantTransition::Revoke));
    assert_eq!(ledger.release("a2", "sid", is_live), None);
    assert!(ledger.entries.is_empty());
}

#[test]
fn group_grant_ledger_coordinates_concurrent_subprocesses_under_file_lock() {
    use crate::winsandbox::grants::{ProcessOwner, acl_lock_stem};
    const CHILD_LEDGER_DIR: &str = "MARE_TEST_GROUP_LEDGER_DIR";
    const CHILD_READY_FILE: &str = "MARE_TEST_GROUP_READY_FILE";
    const CHILD_GO_FILE: &str = "MARE_TEST_GROUP_GO_FILE";
    const READ: u32 = 0x0012_00A9;
    const WRITE_ONLY: u32 = 0x0011_0156;
    const MODIFY: u32 = READ | WRITE_ONLY;

    let lock_step = |dir: &Path, target: &Path, f: &mut dyn FnMut(&mut GroupGrantLedger)| {
        let stem = acl_lock_stem(target);
        let lock_path = dir.join(format!("{stem}.lock"));
        let ledger_path = dir.join(format!("{stem}.group-grants.json"));
        let _guard = mare_shared::private::lock_file_blocking(
            &lock_path,
            Some(std::time::Duration::from_secs(5)),
            std::time::Duration::from_millis(5),
            true,
            None,
        )
        .unwrap();
        let mut ledger: GroupGrantLedger =
            std::fs::read_to_string(&ledger_path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        f(&mut ledger);
        if ledger.entries.is_empty() {
            let _ = std::fs::remove_file(&ledger_path);
        } else {
            let bytes = serde_json::to_vec(&ledger).unwrap();
            mare_shared::paths::write_atomic(&ledger_path, &bytes, mare_shared::paths::WriteMode::Private).unwrap();
        }
    };

    if let Some(dir_raw) = std::env::var_os(CHILD_LEDGER_DIR) {
        let dir = PathBuf::from(dir_raw);
        let ready = PathBuf::from(std::env::var_os(CHILD_READY_FILE).unwrap());
        let go = PathBuf::from(std::env::var_os(CHILD_GO_FILE).unwrap());
        let target = dir.join("shared-root");
        let owner = ProcessOwner { pid: std::process::id(), start_time: None };
        let is_live = |o: &ProcessOwner| crate::winsandbox::temp::pid_alive(o.pid);

        lock_step(&dir, &target, &mut |ledger| {
            let out = ledger.acquire("child-modify".into(), owner.clone(), "S-1-5-99".into(), MODIFY, is_live);
            assert_eq!(out, GroupAcquireOutcome { was_empty_for_sid: true, set_mask: Some(MODIFY) });
        });
        std::fs::write(&ready, b"ready").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !go.exists() {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for parent go signal");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        lock_step(&dir, &target, &mut |ledger| {
            // Parent holds READ -> child releasing MODIFY must downgrade to READ, never revoke.
            let tr = ledger.release("child-modify", "S-1-5-99", is_live);
            assert_eq!(tr, Some(GrantTransition::SetMask(READ)));
        });
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("shared-root");
    std::fs::create_dir_all(&target).unwrap();
    let ready = tmp.path().join("ready");
    let go = tmp.path().join("go");

    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "winsandbox::enhanced::tests::group_grant_ledger_coordinates_concurrent_subprocesses_under_file_lock",
            "--nocapture",
        ])
        .env(CHILD_LEDGER_DIR, tmp.path())
        .env(CHILD_READY_FILE, &ready)
        .env(CHILD_GO_FILE, &go)
        .spawn()
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !ready.exists() {
        assert!(std::time::Instant::now() < deadline, "child never acquired lease");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let owner = ProcessOwner { pid: std::process::id(), start_time: None };
    let is_live = |o: &ProcessOwner| crate::winsandbox::temp::pid_alive(o.pid);

    // Parent acquires READ concurrently while child holds MODIFY -> must preserve MODIFY!
    lock_step(tmp.path(), &target, &mut |ledger| {
        let out = ledger.acquire("parent-read".into(), owner.clone(), "S-1-5-99".into(), READ, is_live);
        assert_eq!(out, GroupAcquireOutcome { was_empty_for_sid: false, set_mask: None });
    });

    std::fs::write(&go, b"go").unwrap();
    assert!(child.wait().unwrap().success());

    // Parent releases last live lease -> now revokes cleanly.
    lock_step(tmp.path(), &target, &mut |ledger| {
        let tr = ledger.release("parent-read", "S-1-5-99", is_live);
        assert_eq!(tr, Some(GrantTransition::Revoke));
    });
    let stem = acl_lock_stem(&target);
    assert!(!tmp.path().join(format!("{stem}.group-grants.json")).exists());
}
