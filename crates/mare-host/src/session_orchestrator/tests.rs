use super::*;
use mare_shared::ui::Mode;

use std::path::Path;

use mlua::{MultiValue, Value};
use serde_json::json;
use tokio::sync::Notify;

use super::host_methods::{host_call_service_json, is_lua_session_busy};
use crate::HostOptions;
use crate::frontend::SESSION_SERVICE;

fn test_opts(cwd: PathBuf) -> HostOptions {
    HostOptions {
        cwd,
        mode: Mode::Print,
        config: json!({
            "shutdown_grace_ms": 50,
            "plugins": { "permissions": { "enabled": false } }
        }),
        load_init: false,
        project_trusted: false,
        args: json!({ "no_session": true }),
        no_user_plugins: true,
    }
}

#[tokio::test]
async fn single_orchestrator_holds_weak_host_without_strong_cycle() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = std::env::temp_dir().join(format!(
                "mare-orch-weak-{}",
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let host = Host::new(test_opts(dir.clone())).await.unwrap();
            let orch = host.orchestrator().expect("Host::new attaches Single orchestrator");
            assert!(!orch.is_multi());
            let weak_host = Arc::downgrade(&host);
            host.shutdown().await;
            drop(host);
            assert!(
                weak_host.upgrade().is_none(),
                "Single SessionOrchestrator must not keep Host alive via a strong reference cycle"
            );
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await;
}

#[test]
fn check_project_scope_allows_unrestricted_and_same_dir_and_rejects_outside() {
    let orch = SessionOrchestrator::new_multi();
    let proj = std::env::temp_dir();
    orch.set_project_cwd(&proj);

    let unrestricted = OrchestratorCaller::host();
    assert!(
        orch.check_project_scope(&unrestricted, "session.create", &proj, Some(Path::new("/nonexistent/other")), || {
            OrchestratorError::denied("denied")
        },)
            .is_ok()
    );

    let restricted = OrchestratorCaller {
        receipt_scope: "peer:1".into(),
        ctx_id: Some(1),
        conn_id: None,
        unrestricted: false,
        may_list: false,
        allow_path: false,
    };
    assert!(
        orch.check_project_scope(&restricted, "session.create", &proj, Some(&proj), || {
            OrchestratorError::denied("denied")
        })
        .is_ok()
    );
    let err = orch
        .check_project_scope(&restricted, "session.create", &proj, Some(Path::new("/nonexistent/other")), || {
            OrchestratorError::denied("outside")
        })
        .unwrap_err();
    assert_eq!(err.code, "denied");
    assert_eq!(err.message, "outside");
}

#[test]
fn op_receipts_are_bounded_at_256_isolated_by_scope_and_cleared_per_session() {
    let orch = SessionOrchestrator::new_multi();
    for i in 0..257 {
        orch.store_receipt(
            "primary",
            "create",
            Some(format!("req-{i}")),
            json!({ "n": i }),
            if i % 2 == 0 { "sid-a" } else { "sid-b" },
            &json!({ "saved": i }),
        );
    }
    assert_eq!(orch.receipts_len(), SESSION_OP_RECEIPT_CAPACITY);
    assert!(orch.lookup_receipt("primary", "create", Some("req-0"), &json!({ "n": 0 })).unwrap().is_none());
    assert_eq!(
        orch.lookup_receipt("primary", "create", Some("req-256"), &json!({ "n": 256 })).unwrap(),
        Some(("sid-a".to_owned(), json!({ "saved": 256 })))
    );
    // Different caller scope does not see primary's receipt.
    assert!(orch.lookup_receipt("peer:7", "create", Some("req-256"), &json!({ "n": 256 })).unwrap().is_none());
    // Mismatched fingerprint returns request_id_conflict.
    let conflict = orch.lookup_receipt("primary", "create", Some("req-256"), &json!({ "n": 999 })).unwrap_err();
    assert_eq!(conflict.code, "request_id_conflict");

    // Removing receipts for sid-a preserves sid-b receipts.
    orch.remove_receipts_for_session("sid-a");
    assert!(orch.lookup_receipt("primary", "create", Some("req-256"), &json!({ "n": 256 })).unwrap().is_none());
    assert_eq!(
        orch.lookup_receipt("primary", "create", Some("req-255"), &json!({ "n": 255 })).unwrap(),
        Some(("sid-b".to_owned(), json!({ "saved": 255 })))
    );
}

#[tokio::test]
async fn replay_receipt_rejects_closed_session_and_evicts_stale_entry() {
    let orch = SessionOrchestrator::new_multi();
    let caller = OrchestratorCaller::host();
    let fp = json!({ "cwd": "/tmp" });
    orch.store_receipt(
        &caller.receipt_scope,
        "create",
        Some("req-dead".into()),
        fp.clone(),
        "sid-dead",
        &json!({ "session_id": "sid-dead", "session_epoch": "ep-1" }),
    );
    let replayed = orch.replay_receipt(&caller, "create", Some("req-dead"), &fp, None).await.unwrap();
    assert!(
        replayed.is_none(),
        "replay_receipt must not return a snapshot for an unloaded/closed session: {replayed:?}"
    );
    assert_eq!(orch.receipts_len(), 0, "stale receipt must be evicted when liveness check fails");
}

#[test]
fn single_close_selector_covers_exact_path_prefix_and_ambiguity() {
    let active_id = Some("abcd1234-0000-0000-0000-000000000001");
    let active_path = Some("/tmp/s1.jsonl");

    // Exact id & exact path close active session.
    assert_eq!(
        match_single_close_selector("abcd1234-0000-0000-0000-000000000001", active_id, active_path, Ok(None)).unwrap(),
        SingleCloseMatch::CloseActive
    );
    assert_eq!(
        match_single_close_selector("/tmp/s1.jsonl", active_id, active_path, Ok(None)).unwrap(),
        SingleCloseMatch::CloseActive
    );
    // Unique >=4-char prefix matching active when resolver finds nothing closes active.
    assert_eq!(
        match_single_close_selector("abcd", active_id, active_path, Ok(None)).unwrap(),
        SingleCloseMatch::CloseActive
    );
    // Short (<4-char) prefix does not match active implicitly.
    assert_eq!(
        match_single_close_selector("abc", active_id, active_path, Ok(None)).unwrap_err().code,
        "unknown_session"
    );
    // Prefix matching active AND resolving to a different persisted session is ambiguous.
    assert_eq!(
        match_single_close_selector("abcd", active_id, active_path, Ok(Some("abcd9999-0000-0000-0000-000000000002")))
            .unwrap_err()
            .code,
        "invalid_arguments"
    );
    // Resolver ambiguity error propagates as invalid_arguments even if active prefix matches.
    assert_eq!(
        match_single_close_selector("abcd", active_id, active_path, Err(("invalid_arguments", "ambiguous".into())))
            .unwrap_err()
            .code,
        "invalid_arguments"
    );
    // Resolved target matching active id closes active.
    assert_eq!(
        match_single_close_selector(
            "my-session-name",
            active_id,
            active_path,
            Ok(Some("abcd1234-0000-0000-0000-000000000001"))
        )
        .unwrap(),
        SingleCloseMatch::CloseActive
    );
    // Resolved target pointing to a different unloaded session is a no-op.
    assert_eq!(
        match_single_close_selector(
            "other-session",
            active_id,
            active_path,
            Ok(Some("99999999-0000-0000-0000-000000000009"))
        )
        .unwrap(),
        SingleCloseMatch::NoopUnloaded
    );
}

#[tokio::test]
async fn single_orchestrator_rejects_cross_cwd_session_create() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir_a = std::env::temp_dir().join(format!("mare-orch-n3-a-{ts}"));
            let dir_b = std::env::temp_dir().join(format!("mare-orch-n3-b-{ts}"));
            std::fs::create_dir_all(&dir_a).unwrap();
            std::fs::create_dir_all(&dir_b).unwrap();
            let host = Host::new(test_opts(dir_a.clone())).await.unwrap();
            let orch = host.orchestrator().expect("Host::new attaches Single orchestrator");
            assert!(!orch.is_multi());
            let caller = OrchestratorCaller::host();

            let err = orch
                .create(&caller, &host, &json!({ "cwd": dir_b.to_string_lossy() }))
                .await
                .expect_err("single-host session.create with different cwd must be rejected");
            assert_eq!(
                err.code, "unsupported",
                "cross-cwd create in Capacity::Single must fail with unsupported: {err:?}"
            );

            // Same cwd (even unnormalized) must still be allowed.
            let same = orch.create(&caller, &host, &json!({ "cwd": dir_a.join(".").to_string_lossy() })).await;
            assert!(same.is_ok(), "same-cwd create in Capacity::Single must succeed: {same:?}");

            host.shutdown().await;
            let _ = std::fs::remove_dir_all(&dir_a);
            let _ = std::fs::remove_dir_all(&dir_b);
        })
        .await;
}

struct StubLifecycleExt {
    base_cwd: PathBuf,
    selectors: RefCell<HashMap<String, PathBuf>>,
    opened_ids: RefCell<Vec<String>>,
    rollback_ids: RefCell<Vec<String>>,
    closed_ids: RefCell<Vec<String>>,
    fail_create_get: Cell<bool>,
    fail_load_get: Cell<bool>,
    enable_project_plugins: Cell<bool>,
    pause_apply_defaults: RefCell<Option<(Rc<Notify>, Rc<Notify>)>>,
    pause_resolve_selector: RefCell<Option<(Rc<Notify>, Rc<Notify>)>>,
}

impl StubLifecycleExt {
    fn new(base_cwd: PathBuf) -> Self {
        Self {
            base_cwd,
            selectors: RefCell::new(HashMap::new()),
            opened_ids: RefCell::new(Vec::new()),
            rollback_ids: RefCell::new(Vec::new()),
            closed_ids: RefCell::new(Vec::new()),
            fail_create_get: Cell::new(false),
            fail_load_get: Cell::new(false),
            enable_project_plugins: Cell::new(false),
            pause_apply_defaults: RefCell::new(None),
            pause_resolve_selector: RefCell::new(None),
        }
    }
}

impl OrchestratorExt for StubLifecycleExt {
    fn clean_opts(
        &self,
        cwd_override: Option<&str>,
        no_session_override: Option<bool>,
    ) -> Result<HostOptions, OrchestratorError> {
        let cwd = cwd_override.map(PathBuf::from).unwrap_or_else(|| self.base_cwd.clone());
        let mut opts = test_opts(cwd);
        if no_session_override == Some(false) {
            opts.args = json!({});
        }
        if self.enable_project_plugins.get() {
            opts.no_user_plugins = false;
            opts.project_trusted = true;
        }
        Ok(opts)
    }

    fn before_ready(
        &self,
        _caller: &OrchestratorCaller,
        _pre_sid: Option<String>,
        host: Arc<Host>,
    ) -> Pin<Box<dyn Future<Output = ()>>> {
        let should_fail = self.fail_load_get.replace(false);
        Box::pin(async move {
            if should_fail {
                let svc = host.service_table(SESSION_SERVICE).expect("session service table");
                let fail_fn =
                    mare_shared::lua::reg::test_sync_fn(host.lua(), |_, _: MultiValue| -> mlua::Result<Value> {
                        Err(mlua::Error::runtime("injected load get failure"))
                    })
                    .unwrap();
                svc.set("get", fail_fn).unwrap();
            }
        })
    }

    fn rollback_before_ready(&self, _caller: &OrchestratorCaller, sid: &str, _host: &Arc<Host>) {
        self.rollback_ids.borrow_mut().push(sid.to_owned());
    }

    fn apply_defaults(&self, rt: &Rc<SessionRuntime>) -> Pin<Box<dyn Future<Output = ()>>> {
        let should_fail = self.fail_create_get.replace(false);
        let pause = self.pause_apply_defaults.borrow_mut().take();
        let host = Arc::clone(&rt.host);
        Box::pin(async move {
            if let Some((entered, release)) = pause {
                entered.notify_waiters();
                release.notified().await;
            }
            if should_fail {
                let svc = host.service_table(SESSION_SERVICE).expect("session service table");
                let fail_fn =
                    mare_shared::lua::reg::test_sync_fn(host.lua(), |_, _: MultiValue| -> mlua::Result<Value> {
                        Err(mlua::Error::runtime("injected create get failure"))
                    })
                    .unwrap();
                svc.set("get", fail_fn).unwrap();
            }
        })
    }

    fn opened(
        &self,
        _caller: &OrchestratorCaller,
        rt: &Rc<SessionRuntime>,
        _make_default: bool,
        _subscribe: Option<bool>,
    ) -> Pin<Box<dyn Future<Output = ()>>> {
        self.opened_ids.borrow_mut().push(rt.session_id.clone());
        Box::pin(async {})
    }

    fn closed(&self, session_id: &str) {
        self.closed_ids.borrow_mut().push(session_id.to_owned());
    }

    fn resolve_selector(
        &self,
        _anchor: &Arc<Host>,
        _caller: &OrchestratorCaller,
        selector: &str,
        _include_archived: bool,
    ) -> Pin<Box<dyn Future<Output = Result<String, OrchestratorError>>>> {
        let found = self.selectors.borrow().get(selector).map(|p| p.to_string_lossy().into_owned());
        let sel = selector.to_owned();
        let pause = self.pause_resolve_selector.borrow_mut().take();
        Box::pin(async move {
            if let Some((entered, release)) = pause {
                entered.notify_waiters();
                release.notified().await;
            }
            found.ok_or_else(|| OrchestratorError::unknown_session(format!("no session matches `{sel}`")))
        })
    }
}

#[tokio::test]
async fn multi_orchestrator_close_unloaded_persisted_session_is_idempotent_and_enforces_scope() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir_a = std::env::temp_dir().join(format!("mare-orch-close-a-{ts}"));
            let dir_b = std::env::temp_dir().join(format!("mare-orch-close-b-{ts}"));
            std::fs::create_dir_all(&dir_a).unwrap();
            std::fs::create_dir_all(&dir_b).unwrap();

            let sid_a = "aaaa1111-0000-0000-0000-000000000001";
            let sid_b = "bbbb2222-0000-0000-0000-000000000002";
            let path_a = dir_a.join("a.jsonl");
            let path_b = dir_b.join("b.jsonl");
            std::fs::write(
                &path_a,
                format!("{}\n", json!({ "type": "session", "version": 4, "session_id": sid_a, "cwd": dir_a })),
            )
            .unwrap();
            std::fs::write(
                &path_b,
                format!("{}\n", json!({ "type": "session", "version": 4, "session_id": sid_b, "cwd": dir_b })),
            )
            .unwrap();

            let orch = SessionOrchestrator::new_multi();
            let ext = Rc::new(StubLifecycleExt::new(dir_a.clone()));
            *ext.selectors.borrow_mut() = HashMap::from([
                (sid_a.to_owned(), path_a.clone()),
                ("aaaa".to_owned(), path_a.clone()),
                (sid_b.to_owned(), path_b.clone()),
            ]);
            orch.set_ext(ext.clone());

            let anchor = Host::new(test_opts(dir_a.clone())).await.unwrap();
            let owner = OrchestratorCaller::host();
            let restricted = OrchestratorCaller {
                receipt_scope: "peer:9".into(),
                ctx_id: Some(9),
                conn_id: None,
                unrestricted: false,
                may_list: false,
                allow_path: false,
            };

            // Unloaded persisted session closes idempotently with {} when expected_epoch is omitted
            // without emitting `ext.closed` (which could wipe a concurrently loaded runtime).
            let ok = orch.close(&owner, &anchor, &json!({ "session_id": sid_a })).await.unwrap();
            assert_eq!(ok, json!({}));
            assert!(
                ext.closed_ids.borrow().is_empty(),
                "idempotent close of an already-unloaded session must not invoke ext.closed: {:?}",
                ext.closed_ids.borrow()
            );

            // Passing expected_epoch for an unloaded session returns stale_session (matching single-host mode).
            let stale = orch
                .close(&owner, &anchor, &json!({ "session_id": sid_a, "expected_epoch": "old-epoch" }))
                .await
                .unwrap_err();
            assert_eq!(stale.code, "stale_session");

            // Prefix selector resolving to a different exact session_id does not silently succeed as no-op.
            let prefix_err = orch.close(&owner, &anchor, &json!({ "session_id": "aaaa" })).await.unwrap_err();
            assert_eq!(prefix_err.code, "unknown_session");

            // Truly unknown session fails with unknown_session.
            let missing = orch.close(&owner, &anchor, &json!({ "session_id": "missing-id" })).await.unwrap_err();
            assert_eq!(missing.code, "unknown_session");

            // Restricted caller closing an unloaded persisted session outside its project fails closed.
            let cross = orch.close(&restricted, &anchor, &json!({ "session_id": sid_b })).await.unwrap_err();
            assert_eq!(cross.code, "unknown_session");

            anchor.shutdown().await;
            let _ = orch.shutdown_all().await;
            let _ = std::fs::remove_dir_all(&dir_a);
            let _ = std::fs::remove_dir_all(&dir_b);
        })
        .await;
}

#[tokio::test]
async fn multi_orchestrator_reclaims_runtime_when_post_create_or_fork_session_get_fails() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir = std::env::temp_dir().join(format!("mare-orch-reclaim-{ts}"));
            std::fs::create_dir_all(&dir).unwrap();

            let orch = SessionOrchestrator::new_multi();
            let ext = Rc::new(StubLifecycleExt::new(dir.clone()));
            ext.fail_create_get.set(true);
            orch.set_ext(ext.clone());

            let anchor = Host::new(test_opts(dir.clone())).await.unwrap();
            let caller = OrchestratorCaller::host();

            // 1. Multi-host session.create failure during post-create session.get must close & remove the runtime.
            let create_err = orch
                .create(&caller, &anchor, &json!({ "request_id": "req-create-fail" }))
                .await
                .expect_err("injected session.get failure must fail session.create");
            assert!(create_err.message.contains("injected create get failure"), "{create_err:?}");
            assert!(
                orch.sessions.borrow().is_empty(),
                "failed session.create must not leak a live runtime: {:?}",
                orch.sessions.borrow().keys().collect::<Vec<_>>()
            );
            assert_eq!(ext.closed_ids.borrow().len(), 1, "ext.closed must be called for reclaimed create runtime");
            assert_eq!(orch.receipts_len(), 0, "failed create must not store a receipt");

            // 2. Multi-host session.fork failure during post-fork session.get must close & remove the forked runtime.
            let mut src_opts = test_opts(dir.clone());
            src_opts.args = json!({});
            let src = orch.create_session(src_opts).await.unwrap();
            let src_sid = src.session_id.clone();
            let src_owner = host_call_service_json(&src.host, SESSION_SERVICE, "identity", vec![]).await.unwrap();
            let _ = host_call_service_json(
                &src.host,
                SESSION_SERVICE,
                "persist_message",
                vec![json!({
                    "message": { "role": "user", "content": [{ "type": "text", "text": "seed" }] },
                    "durable": true,
                    "owner": src_owner,
                })],
            )
            .await
            .unwrap();
            let _ = host_call_service_json(
                &src.host,
                SESSION_SERVICE,
                "record_run_end",
                vec![json!({
                    "run_id": "run-seed",
                    "owner": src_owner,
                })],
            )
            .await
            .unwrap();
            let src_path = host_session_info_field(&src.host, "path").await;
            // Inject a `session.get` failure on the forked Host during boot (before `ext.opened` runs).
            let plugin_dir = dir.join(".mare").join("plugins");
            std::fs::create_dir_all(&plugin_dir).unwrap();
            std::fs::write(
                plugin_dir.join("fail-fork-get.lua"),
                r#"return {
                        name = "fail-fork-get",
                        inject = { "session" },
                        apply = function(ctx)
                            if mare.args and mare.args.fork_session then
                                ctx:on("app/ready", function()
                                    local orig = mare.contracts.is_peer
                                    mare.contracts.is_peer = function(...)
                                        mare.contracts.is_peer = orig
                                        error("injected fork get failure")
                                    end
                                end)
                            end
                        end,
                    }"#,
            )
            .unwrap();
            ext.enable_project_plugins.set(true);
            ext.opened_ids.borrow_mut().clear();
            let fork_err = orch
                .fork(&caller, &anchor, &json!({ "session_id": src_sid, "request_id": "req-fork-fail" }))
                .await
                .expect_err("injected session.get failure must fail session.fork");
            assert!(fork_err.message.contains("injected fork get failure"), "{fork_err:?}");
            assert!(
                ext.opened_ids.borrow().is_empty(),
                "failed session.fork must not call ext.opened before session.get succeeds: {:?}",
                ext.opened_ids.borrow()
            );
            assert_eq!(
                orch.sessions.borrow().keys().cloned().collect::<Vec<_>>(),
                vec![src_sid.clone()],
                "failed session.fork must leave only the source runtime"
            );
            assert_eq!(ext.closed_ids.borrow().len(), 2, "ext.closed must be called for reclaimed fork runtime");
            assert_eq!(orch.receipts_len(), 0, "failed fork must not store a receipt");

            anchor.shutdown().await;
            let _ = orch.shutdown_all().await;
            if let Some(p) = src_path {
                let p = PathBuf::from(p);
                let _ = std::fs::remove_file(&p);
                let _ = std::fs::remove_file(mare_store::lock_path(&p));
            }
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await;
}

#[tokio::test]
async fn multi_orchestrator_load_fails_before_opened_and_reclaims_new_runtime_on_get_error() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir = std::env::temp_dir().join(format!("mare-orch-load-get-fail-{ts}"));
            std::fs::create_dir_all(&dir).unwrap();

            let sid = "cccc3333-0000-0000-0000-000000000003";
            let path = dir.join("c.jsonl");
            std::fs::write(
                &path,
                format!(
                    "{}\n{}\n",
                    json!({ "type": "session", "version": 3, "session_id": sid, "cwd": dir }),
                    json!({ "type": "message", "entry_id": "m1", "parent_entry_id": null, "message": { "role": "user", "content": "hi" } }),
                ),
            )
            .unwrap();

            let orch = SessionOrchestrator::new_multi();
            let ext = Rc::new(StubLifecycleExt::new(dir.clone()));
            ext.selectors.borrow_mut().insert(sid.to_owned(), path.clone());
            ext.selectors.borrow_mut().insert(path.to_string_lossy().into_owned(), path.clone());
            ext.fail_load_get.set(true);
            orch.set_ext(ext.clone());

            let anchor = Host::new(test_opts(dir.clone())).await.unwrap();
            let caller = OrchestratorCaller::host();

            // 1. Newly loaded runtime: `session.get` fails -> runtime is reclaimed, before_ready rolled back,
            //    `ext.closed` called, and `ext.opened` is NEVER called.
            let err = orch
                .load(&caller, &anchor, &json!({ "session_id": sid }))
                .await
                .expect_err("injected session.get failure must fail session.load");
            assert!(err.message.contains("injected load get failure"), "{err:?}");
            assert!(
                orch.sessions.borrow().is_empty(),
                "failed session.load must reclaim the newly created runtime: {:?}",
                orch.sessions.borrow().keys().collect::<Vec<_>>()
            );
            assert!(
                ext.opened_ids.borrow().is_empty(),
                "failed session.load must not call ext.opened before session.get succeeds: {:?}",
                ext.opened_ids.borrow()
            );
            assert_eq!(ext.rollback_ids.borrow().as_slice(), &[sid]);
            assert_eq!(ext.closed_ids.borrow().as_slice(), &[sid]);

            // 2. Reused already-loaded runtime: `session.get` fails -> `ext.opened` is NOT called and
            //    the existing runtime remains loaded (not closed).
            let ok_snap = orch.load(&caller, &anchor, &json!({ "session_id": sid })).await.unwrap();
            assert_eq!(ok_snap["session_id"], json!(sid));
            ext.opened_ids.borrow_mut().clear();
            ext.closed_ids.borrow_mut().clear();

            let rt = orch.session(sid).expect("loaded session runtime");
            let svc = rt.host.service_table(SESSION_SERVICE).expect("session service table");
            let fail_fn = mare_shared::lua::reg::test_sync_fn(
                rt.host.lua(),
                |_, _: MultiValue| -> mlua::Result<Value> {
                    Err(mlua::Error::runtime("injected reuse get failure"))
                },
            )
            .unwrap();
            svc.set("get", fail_fn).unwrap();

            let reuse_by_id = orch
                .load(&caller, &anchor, &json!({ "session_id": sid }))
                .await
                .expect_err("reused runtime get failure by id must error");
            assert!(reuse_by_id.message.contains("injected reuse get failure"), "{reuse_by_id:?}");
            assert!(
                ext.opened_ids.borrow().is_empty(),
                "failed reuse load by id must not call ext.opened: {:?}",
                ext.opened_ids.borrow()
            );

            let reuse_by_path = orch
                .load(&caller, &anchor, &json!({ "path": path.to_string_lossy() }))
                .await
                .expect_err("reused runtime get failure by path must error");
            assert!(reuse_by_path.message.contains("injected reuse get failure"), "{reuse_by_path:?}");
            assert!(
                ext.opened_ids.borrow().is_empty(),
                "failed reuse load by path must not call ext.opened: {:?}",
                ext.opened_ids.borrow()
            );
            assert!(orch.session(sid).is_ok(), "failed reuse load must leave existing runtime alive");
            assert!(ext.closed_ids.borrow().is_empty());

            anchor.shutdown().await;
            let _ = orch.shutdown_all().await;
            let _ = std::fs::remove_file(mare_store::lock_path(&path));
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await;
}

#[tokio::test]
async fn concurrent_create_and_fork_request_id_deduplicates_conflicts_and_releases_on_error() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir = std::env::temp_dir().join(format!("mare-orch-inflight-req-{ts}"));
            std::fs::create_dir_all(&dir).unwrap();

            let orch = SessionOrchestrator::new_multi();
            let ext = Rc::new(StubLifecycleExt::new(dir.clone()));
            orch.set_ext(ext.clone());

            let anchor = Host::new(test_opts(dir.clone())).await.unwrap();
            let caller = OrchestratorCaller::host();

            // 1. Overlapping `session.create` with same request_id + same params shares one creation,
            //    while a concurrent request with different params fails immediately with request_id_conflict.
            let entered = Rc::new(Notify::new());
            let release = Rc::new(Notify::new());
            *ext.pause_apply_defaults.borrow_mut() = Some((Rc::clone(&entered), Rc::clone(&release)));

            let orch1 = Rc::clone(&orch);
            let caller1 = caller.clone();
            let anchor1 = Arc::clone(&anchor);
            let first = tokio::task::spawn_local(async move {
                orch1.create(&caller1, &anchor1, &json!({ "request_id": "req-dup-create", "name": "alpha" })).await
            });
            entered.notified().await;

            // Overlapping different fingerprint -> immediate conflict.
            let conflict = orch
                .create(&caller, &anchor, &json!({ "request_id": "req-dup-create", "name": "beta" }))
                .await
                .expect_err("different params while in-flight must return request_id_conflict");
            assert_eq!(conflict.code, "request_id_conflict");

            // Overlapping same fingerprint -> waits for first and receives identical session snapshot.
            let orch2 = Rc::clone(&orch);
            let caller2 = caller.clone();
            let anchor2 = Arc::clone(&anchor);
            let second = tokio::task::spawn_local(async move {
                orch2.create(&caller2, &anchor2, &json!({ "request_id": "req-dup-create", "name": "alpha" })).await
            });
            tokio::task::yield_now().await;

            release.notify_waiters();
            let snap1 = first.await.unwrap().expect("first create must succeed");
            let snap2 = second.await.unwrap().expect("second overlapping create must reuse first result");
            assert_eq!(snap1["session_id"], snap2["session_id"], "overlapping creates must return one session");
            assert_eq!(orch.len(), 1, "only one session runtime must be created: {:?}", orch.active_ids());

            // 2. Failure releases the reservation so a later retry with the same request_id succeeds.
            let err_entered = Rc::new(Notify::new());
            let err_release = Rc::new(Notify::new());
            *ext.pause_apply_defaults.borrow_mut() = Some((Rc::clone(&err_entered), Rc::clone(&err_release)));
            ext.fail_create_get.set(true);

            let orch_f1 = Rc::clone(&orch);
            let caller_f1 = caller.clone();
            let anchor_f1 = Arc::clone(&anchor);
            let fail_first = tokio::task::spawn_local(async move {
                orch_f1.create(&caller_f1, &anchor_f1, &json!({ "request_id": "req-fail-release" })).await
            });
            err_entered.notified().await;

            let orch_f2 = Rc::clone(&orch);
            let caller_f2 = caller.clone();
            let anchor_f2 = Arc::clone(&anchor);
            let fail_second = tokio::task::spawn_local(async move {
                orch_f2.create(&caller_f2, &anchor_f2, &json!({ "request_id": "req-fail-release" })).await
            });
            tokio::task::yield_now().await;

            err_release.notify_waiters();
            let e1 = fail_first.await.unwrap().expect_err("first create fails via injected get");
            let e2 = fail_second.await.unwrap().expect_err("waiting create observes failure");
            assert!(e1.message.contains("injected create get failure"), "{e1:?}");
            assert!(e2.message.contains("injected create get failure"), "{e2:?}");
            assert!(orch.in_flight_receipts.borrow().is_empty(), "failure must release in-flight reservation");

            let retry_ok = orch
                .create(&caller, &anchor, &json!({ "request_id": "req-fail-release" }))
                .await
                .expect("subsequent retry after failure must succeed");
            assert!(retry_ok["session_id"].as_str().is_some_and(|s| !s.is_empty()));

            // 3. Cancellation (drop) of the first caller releases the reservation and wakes a
            //    waiting concurrent caller to take over cleanly.
            let cancel_entered = Rc::new(Notify::new());
            let cancel_release = Rc::new(Notify::new());
            *ext.pause_apply_defaults.borrow_mut() = Some((Rc::clone(&cancel_entered), Rc::clone(&cancel_release)));

            let orch_c1 = Rc::clone(&orch);
            let caller_c1 = caller.clone();
            let anchor_c1 = Arc::clone(&anchor);
            let cancel_first = tokio::task::spawn_local(async move {
                orch_c1.create(&caller_c1, &anchor_c1, &json!({ "request_id": "req-cancel-takeover" })).await
            });
            cancel_entered.notified().await;

            let orch_c2 = Rc::clone(&orch);
            let caller_c2 = caller.clone();
            let anchor_c2 = Arc::clone(&anchor);
            let cancel_second = tokio::task::spawn_local(async move {
                orch_c2.create(&caller_c2, &anchor_c2, &json!({ "request_id": "req-cancel-takeover" })).await
            });
            tokio::task::yield_now().await;

            cancel_first.abort();
            let _ = cancel_first.await;
            let takeover_snap = cancel_second
                .await
                .unwrap()
                .expect("waiting caller must take over and succeed after first caller is cancelled");
            assert!(takeover_snap["session_id"].as_str().is_some_and(|s| !s.is_empty()));

            // 4. Overlapping `session.fork` (unloaded persisted session paused in resolve_selector)
            //    creates only one forked runtime and conflicts on different parameters.
            let mut src_opts = test_opts(dir.clone());
            src_opts.args = json!({});
            let src = orch.create_session(src_opts).await.unwrap();
            let src_sid = src.session_id.clone();
            let src_owner = host_call_service_json(&src.host, SESSION_SERVICE, "identity", vec![]).await.unwrap();
            let _ = host_call_service_json(
                &src.host,
                SESSION_SERVICE,
                "persist_message",
                vec![json!({
                    "message": { "role": "user", "content": [{ "type": "text", "text": "seed" }] },
                    "durable": true,
                    "owner": src_owner,
                })],
            )
            .await
            .unwrap();
            let _ = host_call_service_json(
                &src.host,
                SESSION_SERVICE,
                "record_run_end",
                vec![json!({
                    "run_id": "run-seed",
                    "owner": src_owner,
                })],
            )
            .await
            .unwrap();
            let src_path = PathBuf::from(host_session_info_field(&src.host, "path").await.expect("source path"));
            let _ = orch.close_session(&src_sid).await.unwrap();
            ext.selectors.borrow_mut().insert(src_sid.clone(), src_path.clone());
            let before_fork_count = orch.len();

            let fk_entered = Rc::new(Notify::new());
            let fk_release = Rc::new(Notify::new());
            *ext.pause_resolve_selector.borrow_mut() = Some((Rc::clone(&fk_entered), Rc::clone(&fk_release)));

            let orch_fk1 = Rc::clone(&orch);
            let caller_fk1 = caller.clone();
            let anchor_fk1 = Arc::clone(&anchor);
            let src_sid1 = src_sid.clone();
            let fork1 = tokio::task::spawn_local(async move {
                orch_fk1
                    .fork(
                        &caller_fk1,
                        &anchor_fk1,
                        &json!({ "session_id": src_sid1, "request_id": "req-dup-fork", "name": "fork-a" }),
                    )
                    .await
            });
            fk_entered.notified().await;

            let fk_conflict = orch
                .fork(
                    &caller,
                    &anchor,
                    &json!({ "session_id": src_sid, "request_id": "req-dup-fork", "name": "fork-b" }),
                )
                .await
                .expect_err("different fork params while in-flight must return request_id_conflict");
            assert_eq!(fk_conflict.code, "request_id_conflict");

            // Differing only in `expected_epoch` must also return `request_id_conflict`.
            let fk_epoch_conflict = orch
                .fork(
                    &caller,
                    &anchor,
                    &json!({
                        "session_id": src_sid,
                        "request_id": "req-dup-fork",
                        "name": "fork-a",
                        "expected_epoch": "epoch-other",
                    }),
                )
                .await
                .expect_err("fork differing only in expected_epoch must return request_id_conflict");
            assert_eq!(fk_epoch_conflict.code, "request_id_conflict");

            let orch_fk2 = Rc::clone(&orch);
            let caller_fk2 = caller.clone();
            let anchor_fk2 = Arc::clone(&anchor);
            let src_sid2 = src_sid.clone();
            let fork2 = tokio::task::spawn_local(async move {
                orch_fk2
                    .fork(
                        &caller_fk2,
                        &anchor_fk2,
                        &json!({ "session_id": src_sid2, "request_id": "req-dup-fork", "name": "fork-a" }),
                    )
                    .await
            });
            tokio::task::yield_now().await;

            fk_release.notify_waiters();
            let fsnap1 = fork1.await.unwrap().expect("first fork must succeed");
            let fsnap2 = fork2.await.unwrap().expect("second overlapping fork must reuse first result");
            assert_eq!(fsnap1["session_id"], fsnap2["session_id"], "overlapping forks must return one session");
            assert_eq!(orch.len(), before_fork_count + 1, "only one forked runtime must be created");

            anchor.shutdown().await;
            let _ = orch.shutdown_all().await;
            let _ = std::fs::remove_file(&src_path);
            let _ = std::fs::remove_file(mare_store::lock_path(&src_path));
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await;
}

#[tokio::test]
async fn idempotent_unloaded_close_does_not_clear_concurrently_loaded_session() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir = std::env::temp_dir().join(format!("mare-orch-unloaded-close-race-{ts}"));
            std::fs::create_dir_all(&dir).unwrap();

            let sid = "eeee5555-0000-0000-0000-000000000005";
            let path = dir.join("e.jsonl");
            std::fs::write(
                &path,
                format!(
                    "{}\n{}\n",
                    json!({ "type": "session", "version": 3, "session_id": sid, "cwd": dir }),
                    json!({ "type": "message", "entry_id": "m1", "parent_entry_id": null, "message": { "role": "user", "content": "hi" } }),
                ),
            )
            .unwrap();

            let orch = SessionOrchestrator::new_multi();
            let ext = Rc::new(StubLifecycleExt::new(dir.clone()));
            ext.selectors.borrow_mut().insert(sid.to_owned(), path.clone());
            orch.set_ext(ext.clone());

            let anchor = Host::new(test_opts(dir.clone())).await.unwrap();
            let owner = OrchestratorCaller::host();

            let entered = Rc::new(Notify::new());
            let release = Rc::new(Notify::new());
            *ext.pause_resolve_selector.borrow_mut() = Some((Rc::clone(&entered), Rc::clone(&release)));

            // Start closing while `sid` is unloaded; pause inside `resolve_selector`.
            let orch_close = Rc::clone(&orch);
            let owner_close = owner.clone();
            let anchor_close = Arc::clone(&anchor);
            let close_task = tokio::task::spawn_local(async move {
                orch_close.close(&owner_close, &anchor_close, &json!({ "session_id": sid })).await
            });
            entered.notified().await;

            // While `close` is paused resolving the unloaded session, another request loads `sid`.
            let loaded_snap = orch.load(&owner, &anchor, &json!({ "session_id": sid })).await.unwrap();
            assert_eq!(loaded_snap["session_id"], json!(sid));
            assert!(orch.session(sid).is_ok());

            // Resume the stale unloaded close; it returns {} idempotently WITHOUT calling `ext.closed`.
            release.notify_waiters();
            let close_res = close_task.await.unwrap().expect("unloaded close succeeds idempotently");
            assert_eq!(close_res, json!({}));
            assert!(
                ext.closed_ids.borrow().is_empty(),
                "idempotent unloaded close must not call ext.closed on concurrently loaded session: {:?}",
                ext.closed_ids.borrow()
            );
            assert!(orch.session(sid).is_ok(), "concurrently loaded runtime must remain active");

            anchor.shutdown().await;
            let _ = orch.shutdown_all().await;
            let _ = std::fs::remove_file(mare_store::lock_path(&path));
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await;
}

#[tokio::test]
async fn load_and_fork_reject_missing_header_cwd_directory() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir_a = std::env::temp_dir().join(format!("mare-orch-missing-cwd-a-{ts}"));
            let dir_b = std::env::temp_dir().join(format!("mare-orch-missing-cwd-b-{ts}"));
            std::fs::create_dir_all(&dir_a).unwrap();
            std::fs::create_dir_all(&dir_b).unwrap();

            let sid = "ffff6666-0000-0000-0000-000000000006";
            let path = dir_a.join("missing-cwd.jsonl");
            std::fs::write(
                &path,
                format!(
                    "{}\n{}\n",
                    json!({ "type": "session", "version": 3, "session_id": sid, "cwd": dir_b }),
                    json!({ "type": "message", "entry_id": "m1", "parent_entry_id": null, "message": { "role": "user", "content": "hi" } }),
                ),
            )
            .unwrap();
            // Delete project B's directory while the session journal remains on disk.
            std::fs::remove_dir_all(&dir_b).unwrap();

            let orch = SessionOrchestrator::new_multi();
            let ext = Rc::new(StubLifecycleExt::new(dir_a.clone()));
            ext.selectors.borrow_mut().insert(sid.to_owned(), path.clone());
            orch.set_ext(ext.clone());

            let anchor = Host::new(test_opts(dir_a.clone())).await.unwrap();
            let owner = OrchestratorCaller::host();

            let load_err = orch
                .load(&owner, &anchor, &json!({ "session_id": sid }))
                .await
                .expect_err("session.load with deleted header cwd must fail instead of falling back to anchor cwd");
            assert_eq!(load_err.code, "invalid_arguments", "{load_err:?}");
            assert!(load_err.message.contains("no longer exists"), "{load_err:?}");
            assert!(orch.sessions.borrow().is_empty(), "failed load must not spawn a fallback Host");

            let fork_err = orch
                .fork(&owner, &anchor, &json!({ "session_id": sid }))
                .await
                .expect_err("session.fork with deleted header cwd must fail instead of falling back to anchor cwd");
            assert_eq!(fork_err.code, "invalid_arguments", "{fork_err:?}");
            assert!(fork_err.message.contains("no longer exists"), "{fork_err:?}");
            assert!(orch.sessions.borrow().is_empty(), "failed fork must not spawn a fallback Host");

            anchor.shutdown().await;
            let _ = orch.shutdown_all().await;
            let _ = std::fs::remove_file(mare_store::lock_path(&path));
            let _ = std::fs::remove_dir_all(&dir_a);
        })
        .await;
}

#[tokio::test]
async fn close_if_unused_refuses_when_native_agent_scope_is_reserved_without_reporting_plugins() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir = std::env::temp_dir().join(format!("mare-orch-scope-reserve-{ts}"));
            std::fs::create_dir_all(&dir).unwrap();

            let sid = "ffff7777-0000-0000-0000-000000000007";
            let path = dir.join("scope.jsonl");
            std::fs::write(
                &path,
                format!("{}\n", json!({ "type": "session", "version": 3, "session_id": sid, "cwd": dir })),
            )
            .unwrap();

            let orch = SessionOrchestrator::new_multi();
            let ext = Rc::new(StubLifecycleExt::new(dir.clone()));
            ext.selectors.borrow_mut().insert(sid.to_owned(), path.clone());
            orch.set_ext(ext);

            let anchor = Host::new(test_opts(dir.clone())).await.unwrap();
            let owner = OrchestratorCaller::host();

            let snap = orch.load(&owner, &anchor, &json!({ "session_id": sid })).await.unwrap();
            assert_eq!(snap["session_id"], json!(sid));
            let rt = orch.session(sid).unwrap();
            assert!(!is_lua_session_busy(&rt.host), "reporting plugins should be absent/idle in test host");

            let root_scope = rt
                .host
                .lua()
                .app_data_ref::<crate::agent_tree::Scope>()
                .expect("host must attach native agent_tree::Scope")
                .clone();
            let session_scope = root_scope.session_scope();
            let (_child_scope, reservation) = session_scope.reserve().unwrap();

            let held = orch.close(&owner, &anchor, &json!({ "session_id": sid, "if_unused": true })).await.unwrap();
            assert_eq!(
                held,
                json!({ "closed": false, "reason": "in_use" }),
                "active native child scope reservation must block if_unused close even without reporting plugins"
            );
            assert!(orch.session(sid).is_ok(), "runtime must remain intact while reservation is held");

            drop(reservation);
            let closed = orch.close(&owner, &anchor, &json!({ "session_id": sid, "if_unused": true })).await.unwrap();
            assert_eq!(closed, json!({ "closed": true }));
            assert!(orch.session(sid).is_err(), "idle runtime must close once reservation drops");

            anchor.shutdown().await;
            let _ = orch.shutdown_all().await;
            let _ = std::fs::remove_file(mare_store::lock_path(&path));
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await;
}

#[tokio::test]
async fn project_scoped_load_accepts_legacy_70kib_header_matching_cwd_and_rejects_outside_cwd() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir_in = std::env::temp_dir().join(format!("mare-orch-70k-in-{ts}"));
            let dir_out = std::env::temp_dir().join(format!("mare-orch-70k-out-{ts}"));
            std::fs::create_dir_all(&dir_in).unwrap();
            std::fs::create_dir_all(&dir_out).unwrap();

            let sid_in = "ffff8888-0000-0000-0000-000000000008";
            let path_in = dir_in.join("legacy-70k-in.jsonl");
            std::fs::write(
                &path_in,
                format!(
                    "{}\n",
                    json!({
                        "type": "session",
                        "version": 3,
                        "session_id": sid_in,
                        "cwd": dir_in,
                        "meta": { "blob": "m".repeat(70 * 1024) },
                    })
                ),
            )
            .unwrap();

            let sid_out = "ffff9999-0000-0000-0000-000000000009";
            let path_out = dir_in.join("legacy-70k-out.jsonl");
            std::fs::write(
                &path_out,
                format!(
                    "{}\n",
                    json!({
                        "type": "session",
                        "version": 3,
                        "session_id": sid_out,
                        "cwd": dir_out,
                        "meta": { "blob": "m".repeat(70 * 1024) },
                    })
                ),
            )
            .unwrap();

            let orch = SessionOrchestrator::new_multi();
            orch.set_project_cwd(&dir_in);
            let ext = Rc::new(StubLifecycleExt::new(dir_in.clone()));
            ext.selectors.borrow_mut().insert(sid_in.to_owned(), path_in.clone());
            ext.selectors.borrow_mut().insert(sid_out.to_owned(), path_out.clone());
            orch.set_ext(ext);

            let anchor = Host::new(test_opts(dir_in.clone())).await.unwrap();
            let restricted = OrchestratorCaller {
                receipt_scope: "peer:70k".into(),
                ctx_id: Some(7),
                conn_id: None,
                unrestricted: false,
                may_list: true,
                allow_path: false,
            };

            let denied = orch
                .load(&restricted, &anchor, &json!({ "session_id": sid_out }))
                .await
                .expect_err("project-scoped session.load must reject 70 KiB session whose cwd is outside project");
            assert_eq!(denied.code, "invalid_arguments", "{denied:?}");
            assert!(orch.session(sid_out).is_err());

            let loaded = orch
                .load(&restricted, &anchor, &json!({ "session_id": sid_in }))
                .await
                .expect("project-scoped session.load must read 70 KiB legacy header matching project cwd");
            assert_eq!(loaded["session_id"], json!(sid_in));

            anchor.shutdown().await;
            let _ = orch.shutdown_all().await;
            let _ = std::fs::remove_file(mare_store::lock_path(&path_in));
            let _ = std::fs::remove_file(mare_store::lock_path(&path_out));
            let _ = std::fs::remove_dir_all(&dir_in);
            let _ = std::fs::remove_dir_all(&dir_out);
        })
        .await;
}

#[tokio::test]
async fn close_session_drops_host_and_kernel_lua_vm() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir = std::env::temp_dir().join(format!("mare-orch-drop-{ts}"));
            std::fs::create_dir_all(&dir).unwrap();
            let orch = SessionOrchestrator::new_multi();
            let rt = orch.create_session(test_opts(dir.clone())).await.unwrap();
            let sid = rt.session_id.clone();
            let weak_host = Arc::downgrade(&rt.host);
            let weak_kernel = rt.host.kernel.weak();
            drop(rt);
            orch.close_session(&sid).await.unwrap();
            tokio::task::yield_now().await;
            assert_eq!(ArcWeak::strong_count(&weak_host), 0, "Host strong ref leaked after close_session");
            assert_eq!(
                ArcWeak::strong_count(&weak_kernel),
                0,
                "KernelInner/Lua VM strong ref leaked after close_session"
            );
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await;
}
