//! Unit tests for `approvals/net.rs`.

use super::*;
use crate::{Host, HostOptions};
use mare_binding::netauth::{NetPolicy, approver};
use mare_shared::ui::Mode;

static RESOLVER_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct ResolverGuard<'a> {
    _lock: tokio::sync::MutexGuard<'a, ()>,
}

impl<'a> ResolverGuard<'a> {
    async fn acquire(map: std::collections::HashMap<String, Vec<std::net::IpAddr>>) -> Self {
        let lock = RESOLVER_TEST_LOCK.lock().await;
        mare_binding::netauth::set_resolver_override(Some(map));
        Self { _lock: lock }
    }
}

impl Drop for ResolverGuard<'_> {
    fn drop(&mut self) {
        mare_binding::netauth::set_resolver_override(None);
    }
}

use crate::test_utils::TempDir;

fn opts(cwd: std::path::PathBuf, mode: Mode) -> HostOptions {
    HostOptions {
        cwd,
        mode,
        config: serde_json::json!({}),
        load_init: false,
        project_trusted: false,
        args: serde_json::json!({ "no_session": true }),
        no_user_plugins: true,
    }
}

#[tokio::test]
async fn child_startup_events_use_assigned_session_identity() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let tmp = TempDir::new("mare-net-test");
            let scope = crate::agent_tree::Scope::root(&serde_json::json!({})).unwrap();
            let child = Host::new_child(
                opts(tmp.path().to_path_buf(), Mode::Child),
                None,
                Default::default(),
                scope,
                None,
                None,
                "child-startup-id".into(),
            )
            .await
            .unwrap();

            let (id, epoch) = child.kernel.event_log().session_identity();
            assert_eq!(id.as_deref(), Some("child-startup-id"));
            assert!(epoch.ends_with(":1"), "startup must retain its initial epoch: {epoch}");
            assert_eq!(mare_binding::peers::session_cell(child.lua()).get().as_deref(), Some("child-startup-id"));

            let mut replay =
                child.kernel.subscribe_cursor(Some(&epoch), Some(0), false, Arc::new(|_| Some(true)), None).cursor;
            let mut found_approval = false;
            while let Ok(Some(record)) = replay.try_recv() {
                if let mare_kernel::CursorRecord::Event { event, .. } = record
                    && event.name == "approval/changed"
                {
                    assert_eq!(event.session_id.as_deref(), Some("child-startup-id"));
                    assert_eq!(event.session_epoch, epoch);
                    found_approval = true;
                }
            }
            assert!(found_approval, "startup approval event must be replayable in the child epoch");
            child.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn parent_to_child_explicit_net_approver_delegation_is_isolated() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let tmp = TempDir::new("mare-net-test");
            let p1 = Host::new(opts(tmp.path().to_path_buf(), Mode::Print)).await.unwrap();
            let p2 = Host::new(opts(tmp.path().to_path_buf(), Mode::Print)).await.unwrap();

            let asked1 = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let asked2 = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

            let a1 = asked1.clone();
            let f1 = mare_shared::lua::reg::test_sync_fn(p1.lua(), move |lua, req: mlua::Table| {
                let host: String = req.get("host")?;
                a1.lock().unwrap().push(host);
                let res = lua.create_table()?;
                res.set("decision", "allow")?;
                res.set("grant", "allow")?;
                Ok(res)
            })
            .unwrap();
            // a voter of the host's fiber
            let (c1, o1) = (p1.kernel.host_ctx().unwrap(), p1.kernel.host_owner().unwrap());
            p1.kernel.host_voter(&c1, o1, "net/approval", f1, mare_kernel::HostVoter::default()).unwrap();

            let a2 = asked2.clone();
            let f2 = mare_shared::lua::reg::test_sync_fn(p2.lua(), move |lua, req: mlua::Table| {
                let host: String = req.get("host")?;
                a2.lock().unwrap().push(host);
                let res = lua.create_table()?;
                res.set("decision", "deny")?;
                Ok(res)
            })
            .unwrap();
            let (c2, o2) = (p2.kernel.host_ctx().unwrap(), p2.kernel.host_owner().unwrap());
            p2.kernel.host_voter(&c2, o2, "net/approval", f2, mare_kernel::HostVoter::default()).unwrap();

            // Child explicitly receives p1's network approver even though p2 was created after p1.
            let scope = crate::agent_tree::Scope::root(&serde_json::json!({})).unwrap();
            let child = Host::new_child(
                opts(tmp.path().to_path_buf(), Mode::Child),
                None,
                Default::default(),
                scope,
                approver(p1.lua()),
                None,
                "child-net-1".into(),
            )
            .await
            .unwrap();
            assert_eq!(child.kernel.event_log().session_identity().0.as_deref(), Some("child-net-1"));

            let child_approver = approver(child.lua());
            assert!(child_approver.is_some());
            // Use an IP-free public hostname with resolver override so no real DNS is needed.
            let _resolver = ResolverGuard::acquire(std::collections::HashMap::from([(
                "delegated.test".to_string(),
                vec!["93.184.216.34".parse().unwrap()],
            )]))
            .await;
            let res = NetPolicy::deny_all().authorize("delegated.test", 443, child_approver.as_ref()).await;
            drop(_resolver);
            assert!(res.is_ok(), "{res:?}");
            assert_eq!(*asked1.lock().unwrap(), vec!["delegated.test", "delegated.test"]);
            assert!(asked2.lock().unwrap().is_empty());

            // A child created without an explicit parent approver fails closed.
            let scope2 = crate::agent_tree::Scope::root(&serde_json::json!({})).unwrap();
            let orphan = Host::new_child(
                opts(tmp.path().to_path_buf(), Mode::Child),
                None,
                Default::default(),
                scope2,
                None,
                None,
                "child-net-2".into(),
            )
            .await
            .unwrap();
            assert_eq!(orphan.kernel.event_log().session_identity().0.as_deref(), Some("child-net-2"));
            assert!(approver(orphan.lua()).is_none());
            assert!(
                NetPolicy::deny_all().authorize("delegated.test", 443, approver(orphan.lua()).as_ref()).await.is_err()
            );

            orphan.shutdown().await;
            child.shutdown().await;
            p2.shutdown().await;
            p1.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn net_cache_hit_rechecks_when_policy_epoch_changes_during_yield() {
    const EVENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
    tokio::task::LocalSet::new()
        .run_until(async {
            let tmp = TempDir::new("mare-net-test");
            let h = Host::new(opts(tmp.path().to_path_buf(), Mode::Print)).await.unwrap();

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let entered_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(entered_tx)));
            let release_rx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
            let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

            let lua = h.lua();
            // voters of the host's fiber
            let (hc, ho) = (h.kernel.host_ctx().unwrap(), h.kernel.host_owner().unwrap());
            let (resolved_tx, mut resolved_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let on_resolved = mare_shared::lua::reg::test_sync_fn(lua, move |_, event: mlua::Table| {
                let result: mlua::Table = event.get("result")?;
                let _ = resolved_tx.send(result.get("decision")?);
                Ok(())
            })
            .unwrap();
            h.kernel.host_on(&hc, ho, "approval/resolved", on_resolved, mare_kernel::HostOn::default()).unwrap();
            let c_calls = calls.clone();
            let f = mare_shared::lua::reg::test_async_fn(lua, move |lua, ()| {
                let c_calls = c_calls.clone();
                let entered_tx = entered_tx.clone();
                let release_rx = release_rx.clone();
                async move {
                    let n = c_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    // 1st + 2nd calls populate cache (pre-check + post-check); 3rd call is cache-hit recheck.
                    if n == 2 {
                        if let Some(tx) = entered_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = release_rx.lock().await.take() {
                            let _ = rx.await;
                        }
                    }
                    let t = lua.create_table()?;
                    t.set("decision", "allow")?;
                    t.set("grant", "allow_session")?;
                    Ok(t)
                }
            })
            .unwrap();
            h.kernel.host_voter(&hc, ho, "net/approval", f, mare_kernel::HostVoter::default()).unwrap();

            let _resolver = ResolverGuard::acquire(std::collections::HashMap::from([(
                "epoch-race.test".to_string(),
                vec!["93.184.216.34".parse().unwrap()],
            )]))
            .await;
            let ap = mare_binding::netproxy::approver(lua).unwrap();
            let first = mare_binding::netauth::NetPolicy::deny_all().authorize("epoch-race.test", 443, Some(&ap)).await;
            assert!(first.is_ok(), "first request should be cached as allow_session: {first:?}");
            let first_resolved = tokio::time::timeout(EVENT_TIMEOUT, resolved_rx.recv())
                .await
                .expect("first approval event timed out")
                .expect("approval event listener closed");
            assert!(first_resolved.starts_with("allow"), "{first_resolved}");

            let policy = mare_binding::netauth::NetPolicy::deny_all();
            let mut second = Box::pin(policy.authorize("epoch-race.test", 443, Some(&ap)));
            tokio::select! {
                biased;
                res = &mut second => panic!("cache recheck returned before the voter was released: {res:?}"),
                entered = tokio::time::timeout(EVENT_TIMEOUT, entered_rx) => {
                    entered.expect("cache recheck timed out").unwrap();
                }
            }

            // Register a new net/approval deny listener while the cache-hit recheck is yielding.
            let deny_fn = mare_shared::lua::reg::test_sync_fn(lua, |lua, ()| {
                let t = lua.create_table()?;
                t.set("decision", "deny")?;
                t.set("reason", "late deny listener")?;
                Ok(t)
            })
            .unwrap();
            h.kernel.host_voter(&hc, ho, "net/approval", deny_fn, mare_kernel::HostVoter::default()).unwrap();
            let (audit_entered_tx, audit_entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (audit_release_tx, audit_release_rx) = tokio::sync::oneshot::channel::<()>();
            let audit_entered_tx = Arc::new(std::sync::Mutex::new(Some(audit_entered_tx)));
            let audit_release_rx = Arc::new(tokio::sync::Mutex::new(Some(audit_release_rx)));
            let on_denial_resolved = mare_shared::lua::reg::test_async_fn(lua, move |_, event: mlua::Table| {
                let entered = audit_entered_tx.clone();
                let release = audit_release_rx.clone();
                async move {
                    let result: mlua::Table = event.get("result")?;
                    if result.get::<String>("decision")? != "deny" {
                        return Err(mlua::Error::runtime("expected resolved denial"));
                    }
                    if let Some(tx) = entered.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release.lock().await.take() {
                        let _ = rx.await;
                    }
                    Ok(())
                }
            })
            .unwrap();
            h.kernel.host_on(&hc, ho, "approval/resolved", on_denial_resolved, mare_kernel::HostOn::default()).unwrap();
            let _ = release_tx.send(());

            tokio::select! {
                biased;
                res = &mut second => panic!("cached denial replied before its audit event: {res:?}"),
                entered = tokio::time::timeout(EVENT_TIMEOUT, audit_entered_rx) => {
                    entered.expect("resolved denial event timed out").unwrap();
                }
            }
            let _ = audit_release_tx.send(());
            let res = tokio::time::timeout(EVENT_TIMEOUT, &mut second).await.expect("cached denial did not reply");
            let decision = tokio::time::timeout(EVENT_TIMEOUT, resolved_rx.recv())
                .await
                .expect("denial event timed out")
                .expect("approval event listener closed");
            drop(_resolver);
            assert!(res.is_err(), "cache-hit recheck must catch newly registered deny listener: {res:?}");
            assert_eq!(decision, "deny", "cached veto must emit its resolved denial");
            h.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn net_ask_freezes_origin_session_and_rejects_after_session_switch() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let tmp = TempDir::new("mare-net-test");
            let h = Host::new(opts(tmp.path().to_path_buf(), Mode::Print)).await.unwrap();
            let lua = h.lua();
            let (hc, ho) = (h.kernel.host_ctx().unwrap(), h.kernel.host_owner().unwrap());

            lua.load(
                r#"
                    VOTES = 0
                    RESOLVED = {}
                    "#,
            )
            .exec()
            .unwrap();
            h.apply_session_identity(Some("s1".into()), true).unwrap();

            let voter = mare_shared::lua::reg::test_sync_fn(lua, |lua, ()| {
                let n: i64 = lua.globals().get("VOTES")?;
                lua.globals().set("VOTES", n + 1)?;
                let t = lua.create_table()?;
                t.set("decision", "allow")?;
                t.set("grant", "allow_session")?;
                Ok(t)
            })
            .unwrap();
            h.kernel.host_voter(&hc, ho, "net/approval", voter, mare_kernel::HostVoter::default()).unwrap();

            let on_res = mare_shared::lua::reg::test_sync_fn(lua, |lua, ev: mlua::Table| {
                let resolved: mlua::Table = lua.globals().get("RESOLVED")?;
                let res_tbl: mlua::Table = ev.get("result")?;
                let entry = lua.create_table()?;
                entry.set("decision", res_tbl.get::<String>("decision")?)?;
                entry.set("source", res_tbl.get::<String>("source")?)?;
                resolved.set(resolved.raw_len() + 1, entry)?;
                Ok(())
            })
            .unwrap();
            h.kernel.host_on(&hc, ho, "approval/resolved", on_res, mare_kernel::HostOn::default()).unwrap();

            let ap_s1 = mare_binding::netproxy::approver(lua).unwrap();

            // Switch to session s2 before s1's captured approver fires.
            h.apply_session_identity(Some("s2".into()), true).unwrap();

            let _resolver = ResolverGuard::acquire(std::collections::HashMap::from([(
                "frozen-s1.test".to_string(),
                vec!["93.184.216.34".parse().unwrap()],
            )]))
            .await;

            let stale_res = NetPolicy::deny_all().authorize("frozen-s1.test", 443, Some(&ap_s1)).await;
            assert!(stale_res.is_err(), "approver captured in s1 must be rejected after switch to s2: {stale_res:?}");
            let votes_after_stale: i64 = lua.globals().get("VOTES").unwrap();
            assert_eq!(votes_after_stale, 0, "stale s1 NetAsk must not invoke s2 net/approval voter");

            let resolved_len: usize = lua.load("return #RESOLVED").eval().unwrap();
            assert!(resolved_len >= 1, "stale s1 NetAsk must emit approval/resolved");
            let (dec, src): (String, String) =
                lua.load("return RESOLVED[1].decision, RESOLVED[1].source").eval().unwrap();
            assert_eq!((dec.as_str(), src.as_str()), ("deny", "cancelled"));

            // Fresh approver captured in s2 still works and wasn't poisoned by s1.
            let ap_s2 = mare_binding::netproxy::approver(lua).unwrap();
            let s2_res = NetPolicy::deny_all().authorize("frozen-s1.test", 443, Some(&ap_s2)).await;
            drop(_resolver);
            assert!(s2_res.is_ok(), "fresh s2 approver should succeed: {s2_res:?}");

            h.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn net_ask_inflight_when_session_switches_never_caches_or_allows() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let tmp = TempDir::new("mare-net-test");
            let h = Host::new(opts(tmp.path().to_path_buf(), Mode::Print)).await.unwrap();
            let lua = h.lua();
            let (hc, ho) = (h.kernel.host_ctx().unwrap(), h.kernel.host_owner().unwrap());

            h.apply_session_identity(Some("s1".into()), true).unwrap();

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
            let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
            let voter = mare_shared::lua::reg::test_async_fn(lua, move |lua, ()| {
                let entered_tx = entered_tx.clone();
                let release_rx = release_rx.clone();
                async move {
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release_rx.lock().await.take() {
                        let _ = rx.await;
                    }
                    let t = lua.create_table()?;
                    t.set("decision", "allow")?;
                    t.set("grant", "allow_session")?;
                    Ok(t)
                }
            })
            .unwrap();
            h.kernel.host_voter(&hc, ho, "net/approval", voter, mare_kernel::HostVoter::default()).unwrap();

            let ap_s1 = mare_binding::netproxy::approver(lua).unwrap();
            let _resolver = ResolverGuard::acquire(std::collections::HashMap::from([(
                "inflight-switch.test".to_string(),
                vec!["93.184.216.34".parse().unwrap()],
            )]))
            .await;

            let req = tokio::task::spawn_local({
                let ap = ap_s1.clone();
                async move { NetPolicy::deny_all().authorize("inflight-switch.test", 443, Some(&ap)).await }
            });
            entered_rx.await.unwrap();

            // Switch session while the s1 NetAsk is paused in the approval gate.
            h.apply_session_identity(Some("s2".into()), true).unwrap();
            let _ = release_tx.send(());

            let res = req.await.unwrap();
            drop(_resolver);
            assert!(
                res.is_err(),
                "in-flight s1 NetAsk must be cancelled/denied when session switches mid-approval: {res:?}"
            );
            h.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn child_inherited_net_approver_rejects_after_parent_s1_s2_s1_switch_and_cancels_recheck() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let tmp = TempDir::new("mare-net-test");
            let parent = Host::new(opts(tmp.path().to_path_buf(), Mode::Print)).await.unwrap();
            let lua = parent.lua();
            let (hc, ho) = (parent.kernel.host_ctx().unwrap(), parent.kernel.host_owner().unwrap());

            parent.apply_session_identity(Some("s1".into()), true).unwrap();

            let scope = crate::agent_tree::Scope::root(&serde_json::json!({})).unwrap();
            let child = Host::new_child(
                opts(tmp.path().to_path_buf(), Mode::Child),
                None,
                Default::default(),
                scope,
                approver(lua),
                None,
                "child-recheck".into(),
            )
            .await
            .unwrap();

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
            let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let c_calls = calls.clone();
            let voter = mare_shared::lua::reg::test_async_fn(lua, move |lua, ()| {
                let n = c_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let entered_tx = entered_tx.clone();
                let release_rx = release_rx.clone();
                async move {
                    // 1st+2nd calls populate s1 cache; 3rd call enters cached recheck_net_policy.
                    if n == 2 {
                        if let Some(tx) = entered_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = release_rx.lock().await.take() {
                            let _ = rx.await;
                        }
                    }
                    let t = lua.create_table()?;
                    t.set("decision", "allow")?;
                    t.set("grant", "allow_session")?;
                    Ok(t)
                }
            })
            .unwrap();
            parent.kernel.host_voter(&hc, ho, "net/approval", voter, mare_kernel::HostVoter::default()).unwrap();

            let _resolver = ResolverGuard::acquire(std::collections::HashMap::from([(
                "child-recheck.test".to_string(),
                vec!["93.184.216.34".parse().unwrap()],
            )]))
            .await;

            // Prime s1 cache while parent is on initial s1 epoch.
            let child_ap = approver(child.lua()).expect("child inherits parent approver");
            assert!(NetPolicy::deny_all().authorize("child-recheck.test", 443, Some(&child_ap)).await.is_ok());

            // Second call hits cache -> enters recheck_net_policy and blocks on voter without releasing.
            let blocking_recheck = tokio::task::spawn_local({
                let ap = child_ap.clone();
                async move { NetPolicy::deny_all().authorize("child-recheck.test", 443, Some(&ap)).await }
            });
            entered_rx.await.unwrap();

            // Switch s1 -> s2 -> s1 (new epoch on the same session_id) must immediately cancel the
            // blocked recheck_net_policy without waiting for the voter.
            parent.apply_session_identity(Some("s2".into()), true).unwrap();
            let ev2 = lua.create_table().unwrap();
            ev2.set("session_id", "s2").unwrap();
            parent.kernel.emit("session/changed", MultiValue::from_vec(vec![Value::Table(ev2)])).await;
            let recheck_res = tokio::time::timeout(std::time::Duration::from_secs(2), blocking_recheck)
                .await
                .expect("session switch must cancel recheck_net_policy immediately")
                .unwrap();
            assert!(recheck_res.is_err(), "cancelled recheck must deny: {recheck_res:?}");
            let _ = release_tx.send(());

            // Even after reloading the same session id `s1`, epoch changed so child's old approver is rejected.
            parent.apply_session_identity(Some("s1".into()), true).unwrap();
            let ev1 = lua.create_table().unwrap();
            ev1.set("session_id", "s1").unwrap();
            parent.kernel.emit("session/changed", MultiValue::from_vec(vec![Value::Table(ev1)])).await;
            let stale_same_id = NetPolicy::deny_all().authorize("child-recheck.test", 443, Some(&child_ap)).await;
            assert!(
                stale_same_id.is_err(),
                "reloaded s1 with new epoch must still reject stale child NetApprover: {stale_same_id:?}"
            );

            drop(_resolver);
            child.shutdown().await;
            parent.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn recheck_net_policy_denies_when_cancelled_or_voter_errors() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let tmp = TempDir::new("mare-net-test");
            let host = Host::new(opts(tmp.path().to_path_buf(), Mode::Print)).await.unwrap();
            host.revoke_session_only_trust().await.unwrap();
            host.revoke_session_only_trust_with_gate().await.unwrap();

            // Session-only trust revocation refuses while reload_active is set, and clears flags once inactive.
            host.workspace.set_trusted(true);
            host.workspace.set_session_only(true);
            host.reload_active.set(true);
            let err = host.revoke_session_only_trust().await.unwrap_err().to_string();
            assert!(err.contains("reload gate"), "{err}");
            host.reload_active.set(false);
            host.revoke_session_only_trust().await.unwrap();
            assert!(!host.workspace.is_session_only());
            assert!(!host.workspace.is_trusted());

            let cancelled = tokio_util::sync::CancellationToken::new();
            cancelled.cancel();
            let (mut tx1, _rx1) = tokio::sync::oneshot::channel();
            assert!(recheck_net_policy(&host, "example.com", 443, &mut tx1, &cancelled).await);

            let active = tokio_util::sync::CancellationToken::new();
            let (hc, ho) = (host.kernel.host_ctx().unwrap(), host.kernel.host_owner().unwrap());
            let err_voter =
                mare_shared::lua::reg::test_sync_fn(host.lua(), |_, _: mlua::MultiValue| -> mlua::Result<Value> {
                    Err(mlua::Error::runtime("voter boom"))
                })
                .unwrap();
            host.kernel.host_voter(&hc, ho, "net/approval", err_voter, mare_kernel::HostVoter::default()).unwrap();
            let (mut tx2, _rx2) = tokio::sync::oneshot::channel();
            assert!(recheck_net_policy(&host, "example.com", 443, &mut tx2, &active).await);

            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn allow_session_network_cache_invalidates_when_sandbox_policy_generation_changes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let tmp = TempDir::new("mare-net-test");
            let host = Host::new(opts(tmp.path().to_path_buf(), Mode::Print)).await.unwrap();
            let lua = host.lua();
            let (hc, ho) = (host.kernel.host_ctx().unwrap(), host.kernel.host_owner().unwrap());
            host.apply_session_identity(Some("s-net-gen".into()), true).unwrap();

            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let c_calls = calls.clone();
            let voter = mare_shared::lua::reg::test_sync_fn(lua, move |lua, ()| {
                c_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let t = lua.create_table()?;
                t.set("decision", "allow")?;
                t.set("grant", "allow_session")?;
                Ok(t)
            })
            .unwrap();
            host.kernel.host_voter(&hc, ho, "net/approval", voter, mare_kernel::HostVoter::default()).unwrap();

            let ap = approver(lua).unwrap();
            let _resolver = ResolverGuard::acquire(std::collections::HashMap::from([(
                "policy-gen.test".to_string(),
                vec!["93.184.216.34".parse().unwrap()],
            )]))
            .await;

            // 1. Under workspace-write, grant `allow_session`; second call hits cache.
            lua.load("mare.proc.sandbox.set_current({ level = 'workspace-write' })").exec().unwrap();
            assert!(NetPolicy::deny_all().authorize("policy-gen.test", 443, Some(&ap)).await.is_ok());
            assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 1);

            // Replace voter with one that denies new prompts but abstains on rechecks? Even simpler:
            // track explicit approval/requested count via event log or remove voter and verify deny!
            // Wait: with a `deny` voter on the second prompt, a cache hit only runs `recheck_net_policy`
            // which would ALSO see `deny`, whereas counting `approval/requested` distinguishes cache hit
            // (0 new `approval/requested`) vs cache miss (1 new `approval/requested`).
            let mut cursor = host.kernel.open_cursor(Arc::new(|name| (name == "approval/requested").then_some(true)));
            // Cache hit under same sandbox generation must NOT emit a new approval/requested.
            assert!(NetPolicy::deny_all().authorize("policy-gen.test", 443, Some(&ap)).await.is_ok());
            assert!(
                cursor.try_recv().ok().flatten().is_none(),
                "same sandbox generation must reuse allow_session cache"
            );

            // 2. Tightening sandbox policy bumps ossandbox generation -> cache must miss and re-prompt.
            lua.load("mare.proc.sandbox.set_current({ level = 'read-only' })").exec().unwrap();
            assert!(NetPolicy::deny_all().authorize("policy-gen.test", 443, Some(&ap)).await.is_ok());
            assert!(
                cursor.try_recv().ok().flatten().is_some(),
                "sandbox policy change must invalidate allow_session network cache and emit approval/requested"
            );

            drop(_resolver);
            host.shutdown().await;
        })
        .await;
}
