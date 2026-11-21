//! Prompt submission (`prompt` and `prompt.try`), idempotency deduplication, and turn lifecycle.

use mare_host::session_state::{PendingPrompt, prompt_content_fingerprint};
use mare_protocol::PROMPT_REQUEST_ID_MAX_BYTES;

use super::dispatch::rpc_err;
use super::input_media::{build_input_opts, build_ordered_input};
use super::*;

#[cfg(test)]
type PromptSpawnedHook = Box<dyn Fn(&tokio_util::sync::CancellationToken) + Send + Sync>;

/// Runs right after the `prompt` task is spawned and before it is first polled.
#[cfg(test)]
pub(super) static TEST_PROMPT_SPAWNED_HOOK: std::sync::Mutex<Option<PromptSpawnedHook>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn run_test_prompt_spawned_hook(cancel: &tokio_util::sync::CancellationToken) {
    let hook = TEST_PROMPT_SPAWNED_HOOK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = hook.as_ref() {
        f(cancel);
    }
}

pub(super) async fn handle_prompt_try(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, proto::RpcError> {
    let invalid = |e: String| rpc_err(proto::ErrorCode::InvalidArguments, e);
    let internal = super::failure;
    let pp: proto::TryPromptParams = params_req(p).map_err(invalid)?;
    if pp.expected_epoch.as_deref().is_some_and(|e| e.trim().is_empty()) {
        return Err(invalid("expected_epoch must not be empty".into()));
    }
    let (rt, current) = match require_session_target(conn, &pp.session_id, pp.expected_epoch.as_deref()).await {
        Ok(pair) => pair,
        Err(e) if e.error_code() == Some("stale_session") => {
            return Ok(serde_json::to_value(proto::TryPromptResult::Stale).unwrap_or(J::Null));
        }
        Err(e) => return Err(e),
    };
    let host = &rt.host;
    if conn.is_owner() && !host.supports_abort_turn() {
        return Err(proto::RpcError::coded("unsupported", "agent does not support turn-scoped cancellation"));
    }
    if conn.output_lost.get() {
        return Err(rpc_err(proto::ErrorCode::Internal, "RPC output disconnected"));
    }
    let internal_gen = current.generation.clone().unwrap_or_default();
    let (blocks, images) = build_ordered_input(conn, host, &pp.text, &pp.attachments, &[]).await?;
    let mut options = serde_json::to_value(pp.options).map_err(|e| internal(e.into()))?;
    if !blocks.is_empty() {
        options["content"] = json!(blocks);
    }
    options["images"] = json!(images);
    if let Some(obj) = options.as_object_mut() {
        obj.remove("peer_message");
    }
    if !conn.is_owner() {
        options["source"] = json!("peer");
    } else if options.get("source").is_none() {
        options["source"] = json!("rpc");
    }
    super::call_service_scoped(
        host,
        "agent",
        "try_prompt",
        vec![J::String(pp.text), json!({"session_id": pp.session_id, "generation": internal_gen}), options],
        true,
    )
    .await
}

pub(super) async fn handle_prompt(conn: &Rc<Conn>, p: &Option<J>) -> Result<J, proto::RpcError> {
    let invalid = |e: String| rpc_err(proto::ErrorCode::InvalidArguments, e);
    let internal = super::failure;
    let cancel = super::request_cancel();
    let pp: proto::PromptParams = params_req(p).map_err(invalid)?;
    let target_cancel = pp
        .session_id
        .as_deref()
        .and_then(|sid| conn.rpc.manager.session(sid).ok())
        .or_else(|| conn.rpc.default_session().ok())
        .map(|rt| rt.host.session_cancel_token());
    let (rt, targeted_identity) = mare_shared::cancel::or_cancel_both(
        resolve_session_target(conn, pp.session_id.as_deref(), None),
        &cancel,
        target_cancel.as_ref(),
    )
    .await
    .map_err(|_| proto::RpcError::coded("cancelled", "connection closed"))??;
    let host = &rt.host;
    let session_cancel = host.session_cancel_token();
    let targeted_identity = pp.session_id.as_ref().map(|_| targeted_identity);
    if let Some(rid) = &pp.request_id
        && rid.len() > PROMPT_REQUEST_ID_MAX_BYTES
    {
        return Err(invalid(format!(
            "requestId is {} bytes; at most {PROMPT_REQUEST_ID_MAX_BYTES} are allowed",
            rid.len()
        )));
    }
    // An empty id cannot be retry-safe (it would dedupe nothing), and the schema says
    // `minLength: 1`: refuse it like an oversized one instead of running unkeyed.
    if pp.request_id.as_deref() == Some("") {
        return Err(invalid("requestId must not be empty".to_string()));
    }
    let check_open = || {
        if conn.closed.get() || cancel.is_cancelled() || session_cancel.is_cancelled() {
            Err(proto::RpcError::coded("cancelled", "connection closed"))
        } else {
            Ok(())
        }
    };
    check_open()?;
    // A replacement agent must support conditional abort before this connection may own
    // a turn; falling back to a global abort could cancel an unrelated peer's turn.
    if conn.is_owner() && !host.supports_abort_turn() {
        return Err(proto::RpcError::coded("unsupported", "agent does not support turn-scoped cancellation"));
    }
    // a blocked startup (`-c` / `--resume` found no session) refuses prompts instead of
    // holding them or running them in a silent new session (SPEC §3.3, §5.3.2); the
    // block lifts with `session.create` / `session.load`
    let resume_err =
        mare_shared::cancel::or_cancel_both(crate::headless::resume_error(host), &cancel, Some(&session_cancel))
            .await
            .map_err(|_| proto::RpcError::coded("cancelled", "connection closed"))?;
    if let Some(err) = resume_err {
        return Err(proto::RpcError::coded(
            "unavailable",
            format!("startup blocked: {err} — session.create or session.load can fix it"),
        ));
    }
    check_open()?;
    let validated_schema = match &pp.output_schema {
        Some(raw) => {
            mare_shared::schema::OutputSchema::compile(raw.clone())
                .map_err(|e| invalid(format!("invalid outputSchema: {e}")))?;
            mare_shared::lua::json_to_lua_lossless(host.lua(), raw)
                .map_err(|e| invalid(format!("invalid outputSchema: {e}")))?;
            Some(raw.clone())
        }
        None => None,
    };
    // idempotency (SPEC §5.8): the same `requestId` in the same session returns the first
    // answer's turn instead of starting another turn
    // the session (id + generation) the idempotency record is keyed to; the agent admits
    // the prompt only into that same session (`expected_session`), so a `session.create`
    // racing ahead of admission can't run it in one session and record it in another
    let mut expected_session: Option<J> = None;
    let pending_key = match pp.request_id.as_deref() {
        Some(rid) => {
            let identity = match targeted_identity {
                Some(id) => Some(id),
                None => {
                    mare_shared::cancel::or_cancel_both(SessionIdentity::current(host), &cancel, Some(&session_cancel))
                        .await
                        .map_err(|_| proto::RpcError::coded("cancelled", "connection closed"))?
                }
            };
            let sid = identity.as_ref().map(|i| i.id.clone()).unwrap_or_default();
            expected_session = identity.as_ref().and_then(SessionIdentity::expected_session);
            check_open()?;
            let content = serde_json::to_string(&json!({
                "text": pp.text,
                "attachments": pp.attachments,
                "content": pp.content,
                "outputSchema": validated_schema,
            }))
            .unwrap_or_default();
            let fingerprint = prompt_content_fingerprint(&content);
            drop(content);
            if let Some((prev_fp, prev)) = host.prompt_receipts.get(&sid, rid) {
                if prev_fp != fingerprint {
                    return Err(proto::RpcError::coded(
                        "request_id_conflict",
                        format!("requestId {rid:?} was already used for a different prompt"),
                    ));
                }
                return Ok(prev);
            }
            let existing_pending = host.prompt_receipts.get_pending(&sid, rid);
            if let Some(pending) = existing_pending {
                if pending.fingerprint != fingerprint {
                    return Err(proto::RpcError::coded(
                        "request_id_conflict",
                        format!("requestId {rid:?} was already used for a different prompt"),
                    ));
                }
                loop {
                    if let Some(res) = pending.result.borrow().as_ref() {
                        return res.clone();
                    }
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            return Err(proto::RpcError::coded("cancelled", "connection closed"));
                        }
                        _ = pending.notify.notified() => {}
                    }
                }
            }
            let pending = Rc::new(PendingPrompt {
                fingerprint,
                notify: Rc::new(tokio::sync::Notify::new()),
                result: RefCell::new(None),
            });
            host.prompt_receipts.insert_pending(sid.clone(), rid.to_string(), pending.clone());
            Some((sid, rid.to_string(), fingerprint, pending))
        }
        None => None,
    };
    struct PendingGuard {
        host: Arc<Host>,
        key: Option<(String, String, [u8; 32], Rc<PendingPrompt>)>,
    }
    impl Drop for PendingGuard {
        fn drop(&mut self) {
            if let Some((sid, rid, _, pending)) = self.key.take() {
                self.host.prompt_receipts.remove_pending(&sid, &rid);
                if pending.result.borrow().is_none() {
                    *pending.result.borrow_mut() =
                        Some(Err(proto::RpcError::core(proto::ErrorCode::Cancelled, "connection closed")));
                }
                pending.notify.notify_waiters();
            }
        }
    }
    let pending_guard = PendingGuard { host: host.clone(), key: pending_key.clone() };
    let make_dup = |v: &J| {
        let mut first = v.clone();
        if let Some(o) = first.as_object_mut() {
            o.remove("result");
            o.insert("duplicate".into(), J::Bool(true));
        }
        first
    };
    let remember_key = pending_key.as_ref().map(|(sid, rid, fp, _)| (sid.clone(), rid.clone(), *fp));
    let remember_host = host.clone();
    let remember = move |v: &J| {
        if let Some((sid, rid, fingerprint)) = &remember_key {
            let first = make_dup(v);
            remember_host.prompt_receipts.insert(sid.clone(), rid.clone(), *fingerprint, first);
        }
    };
    let resolve_pending_ok = {
        let pending = pending_key.as_ref().map(|(_, _, _, p)| p.clone());
        move |v: &J| {
            if let Some(p) = &pending {
                let dup = make_dup(v);
                *p.result.borrow_mut() = Some(Ok(dup));
                p.notify.notify_waiters();
            }
        }
    };
    let resolve_pending_err = {
        let pending = pending_key.as_ref().map(|(_, _, _, p)| p.clone());
        move |e: &proto::RpcError| {
            if let Some(p) = &pending {
                *p.result.borrow_mut() = Some(Err(e.clone()));
                p.notify.notify_waiters();
            }
        }
    };
    let mut opts = build_input_opts(conn, host, &pp.text, &pp.attachments, &pp.content).await?;
    let text = pp.text;
    // the agent tags every event of this run with the turn id (`turn/started`)
    let turn_id = new_turn_id();
    opts["turn_id"] = json!(turn_id);
    if let Some(schema) = validated_schema {
        opts["output_schema"] = schema;
    }
    if let Some(expected) = expected_session {
        opts["expected_session"] = expected;
    }
    if !pp.wait {
        opts["wait"] = J::Bool(false);
    } else if conn.output_lost.get() || conn.closed.get() || cancel.is_cancelled() {
        return Err(rpc_err(proto::ErrorCode::Internal, "RPC output disconnected"));
    }
    let prompt_err = |r: &J| {
        let msg = r.get("error").and_then(J::as_str).unwrap_or("prompt rejected");
        // classified by the kind the agent gave, never by the text: a failure whose text
        // happens to mention output_schema stays internal
        let is_invalid = r.get("error_kind").and_then(J::as_str) == Some("invalid");
        if is_invalid {
            rpc_err(proto::ErrorCode::InvalidArguments, msg.replace("output_schema", "outputSchema"))
        } else {
            // only refusals the agent marked as the caller's to act on keep their message
            // (retry later, re-read the session, drop the media); anything else — a
            // failed queue write, a poisoned session — is internal and stays masked
            match r.get("error_kind").and_then(J::as_str) {
                Some(kind @ ("busy" | "stale_session" | "unsupported")) => proto::RpcError::coded(kind, msg),
                _ => rpc_err(proto::ErrorCode::Internal, msg),
            }
        }
    };

    struct ListenerGuard(Option<mlua::Function>);
    impl Drop for ListenerGuard {
        fn drop(&mut self) {
            if let Some(release) = self.0.take()
                && let Err(e) = release.call::<()>(())
            {
                tracing::warn!("agent/commit listener: {e}");
            }
        }
    }
    let committed = Rc::new(Cell::new(false));
    let c_committed = committed.clone();
    let c_remember = remember.clone();
    let c_resolve = resolve_pending_ok.clone();
    let c_turn_id = turn_id.clone();
    let c_wait = pp.wait;
    let c_fn = host
        .lua()
        .create_function(move |_, args: mlua::MultiValue| {
            let Some(mlua::Value::Table(tbl)) = args.front() else {
                return Ok(mlua::Value::Nil);
            };
            let ev_turn_id: Option<String> = tbl.get("turn_id").ok();
            if ev_turn_id.as_deref() != Some(c_turn_id.as_str()) {
                return Ok(mlua::Value::Nil);
            }
            c_committed.set(true);
            let kind: Option<String> = tbl.get("kind").ok();
            if kind.as_deref() == Some("queued") {
                let v =
                    serde_json::to_value(proto::PromptResult { queued: true, ..Default::default() }).unwrap_or(J::Null);
                c_remember(&v);
                c_resolve(&v);
            } else if kind.as_deref() == Some("started") && c_wait {
                let v = json!({ "started": true, "queued": false, "turnId": c_turn_id });
                c_remember(&v);
                c_resolve(&v);
            }
            Ok(mlua::Value::Nil)
        })
        .map_err(|e| rpc_err(proto::ErrorCode::Internal, e.to_string()))?;
    // a listener of the connection's fiber (CK-3 step 4)
    let ctx_id = conn.ensure_session_ctx(&rt.session_id, host).await?;
    let c_release = super::tree_hooks::connection_table_on(host, ctx_id)
        .and_then(|c_ctx| host.kernel.host_on(&c_ctx, ctx_id, "agent/commit", c_fn, mare_kernel::HostOn::default()))
        .map_err(|e| rpc_err(proto::ErrorCode::Internal, e.to_string()))?;
    // owned from registration on: a cancel that aborts the task before its first poll
    // drops the unpolled future, and with it this guard
    let c_guard = ListenerGuard(Some(c_release));

    let h = host.clone();
    let t = text;
    let wait = pp.wait;
    let task_cancel = cancel.clone();
    let task_committed = committed.clone();
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    let task = tokio::task::spawn_local(async move {
        let _c_guard = c_guard;
        let _pending_guard = pending_guard;
        let res = tokio::select! {
            biased;
            _ = async {
                task_cancel.cancelled().await;
                if task_committed.get() {
                    std::future::pending::<()>().await;
                }
            } => {
                let err = proto::RpcError::coded("cancelled", "connection closed");
                resolve_pending_err(&err);
                let _ = tx.send(Err(err));
                return;
            }
            res = h.prompt(&t, opts) => res,
        };
        let out = match res {
            Ok(ref val) if val.get("rejected").and_then(J::as_bool) == Some(true) => {
                let err = prompt_err(val);
                resolve_pending_err(&err);
                Err(err)
            }
            Ok(val) => {
                if val.get("queued").and_then(J::as_bool) == Some(true) {
                    let v = serde_json::to_value(proto::PromptResult { queued: true, ..Default::default() })
                        .unwrap_or(J::Null);
                    remember(&v);
                    resolve_pending_ok(&v);
                    Ok(v)
                } else if !wait {
                    let actual_turn_id = val.get("turn_id").and_then(J::as_str).unwrap_or(&turn_id).to_string();
                    let v = json!({ "started": true, "queued": false, "turnId": actual_turn_id });
                    remember(&v);
                    resolve_pending_ok(&v);
                    Ok(v)
                } else {
                    let v = json!({ "started": true, "queued": false, "result": val, "turnId": turn_id });
                    remember(&v);
                    resolve_pending_ok(&v);
                    Ok(v)
                }
            }
            Err(e) => {
                let err = internal(e);
                resolve_pending_err(&err);
                Err(err)
            }
        };
        let _ = tx.send(out);
    });
    #[cfg(test)]
    run_test_prompt_spawned_hook(&cancel);
    tokio::select! {
        biased;
        res = &mut rx => res.unwrap_or_else(|_| Err(rpc_err(proto::ErrorCode::Internal, "prompt task dropped"))),
        _ = cancel.cancelled() => {
            if !committed.get() {
                task.abort();
            }
            Err(proto::RpcError::coded("cancelled", "connection closed"))
        }
    }
}
