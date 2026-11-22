//! Host-owned streaming LLM provider registration (`providers.register`).

use std::rc::Weak;

use mare_binding::task::Token;
use tokio_util::sync::CancellationToken;

use super::*;

struct DeltaWorkerGuard {
    tx: Option<mpsc::Sender<J>>,
    worker: Option<tokio::task::JoinHandle<()>>,
}

impl DeltaWorkerGuard {
    async fn finish(mut self) {
        drop(self.tx.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
    }
}

impl Drop for DeltaWorkerGuard {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

fn valid_provider_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

pub(super) async fn handle(conn: &Rc<Conn>, method: &str, params: &Option<J>) -> Result<J, (&'static str, String)> {
    let invalid = |message: String| ("invalid_arguments", message);
    match method {
        methods::PROVIDERS_REGISTER => {
            let def: proto::ProviderRegisterParams = params_req(params).map_err(invalid)?;
            let scope =
                validate_registration_scope(conn, def.scope, def.session_id.as_deref()).await.map_err(error_pair)?;
            if matches!(scope, ResolvedRegistrationScope::All) {
                for rt in resolve_registration_targets(conn, &scope).map_err(error_pair)? {
                    if !conn.allowed_on(&rt.host, methods::PROVIDERS_REGISTER) {
                        return Err(("denied", "`providers.register` requires remote_admin".into()));
                    }
                }
            }
            register(conn, &scope, def).await.map_err(|e| ("invalid_arguments", e.to_string()))
        }
        _ => Err(("method_not_found", "unknown provider operation".into())),
    }
}

fn spawn_delta_worker(
    weak_conn: Weak<Conn>,
    lua: mlua::Lua,
    sink: Function,
    cancel: Option<Token>,
    reg_cancel: CancellationToken,
    mut rx: mpsc::Receiver<J>,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_local(async move {
        while let Some(event) = rx.recv().await {
            let Some(conn) = weak_conn.upgrade() else { break };
            if conn.closed.get()
                || conn.shutdown.get()
                || conn.output_lost.get()
                || !conn.caps.borrow().callbacks
                || reg_cancel.is_cancelled()
                || cancel.as_ref().is_some_and(|t| t.0.is_cancelled())
            {
                break;
            }
            match mare_shared::lua::json_to_lua_lossless(&lua, &event) {
                Ok(lua_event) => {
                    if let Err(err) = sink.call_async::<()>(lua_event).await {
                        tracing::debug!("rpc provider stream sink failed: {err}");
                    }
                }
                Err(err) => {
                    tracing::debug!("rpc provider invalid stream delta payload: {err}");
                }
            }
        }
    })
}

fn request_to_json(lua: &mlua::Lua, req: &Table) -> mlua::Result<(J, Option<String>)> {
    let mut map = serde_json::Map::new();
    let mut model_id = None;
    for pair in req.pairs::<Value, Value>() {
        let (k, v) = pair?;
        let Value::String(ks) = k else { continue };
        let key = ks.to_str()?.to_string();
        if key == "cancel" || key == "_routes" {
            continue;
        }
        if matches!(v, Value::Function(_) | Value::UserData(_) | Value::Thread(_)) {
            continue;
        }
        let jv = mare_shared::lua::strict_lua_to_json(lua, v)?;
        if key == "model" {
            model_id = jv.get("id").and_then(J::as_str).map(str::to_string);
        }
        map.insert(key, jv);
    }
    Ok((J::Object(map), model_id))
}

fn normalize_assistant_message(mut value: J, provider_name: &str, model_id: Option<&str>) -> mlua::Result<J> {
    if let Some(obj) = value.as_object_mut() {
        if let Some(key) = obj.keys().find(|key| key.chars().any(|ch| ch.is_ascii_uppercase())) {
            return Err(mlua::Error::runtime(format!("provider response field `{key}` must use snake_case")));
        }
        if !obj.contains_key("role") {
            obj.insert("role".into(), J::String("assistant".into()));
        }
        if !obj.contains_key("provider") {
            obj.insert("provider".into(), J::String(provider_name.into()));
        }
        if !obj.contains_key("model")
            && let Some(mid) = model_id
        {
            obj.insert("model".into(), J::String(mid.into()));
        }
        if !obj.contains_key("content") {
            obj.insert("content".into(), J::Array(vec![]));
        }
    }
    Ok(value)
}

#[allow(clippy::too_many_arguments)]
async fn install_provider_on(
    conn: &Rc<Conn>,
    session_id: &str,
    host: &Arc<Host>,
    ctx_id: u64,
    id: &str,
    cancel: CancellationToken,
    def: &proto::ProviderRegisterParams,
) -> mlua::Result<()> {
    if !def.replace {
        let existing: Value = mare_shared::authority::act_for(
            None,
            super::tree_hooks::connection_call_on(host, ctx_id, "llm", "provider", def.name.clone()),
        )
        .await?;
        if !existing.is_nil() {
            return Err(mlua::Error::runtime("provider already registered; replacement must be explicit"));
        }
    }

    let lua = host.lua();
    let provider_table = lua.create_table()?;
    provider_table.set("name", def.name.as_str())?;
    if def.replace {
        provider_table.set("replace", true)?;
    }
    let default_model = def.default_model.clone().unwrap_or_else(|| def.models[0].id.clone());
    provider_table.set("default_model", default_model)?;
    provider_table.set("is_configured", lua.create_function(|_, ()| Ok(true))?)?;

    let models_table = lua.create_table()?;
    for spec in &def.models {
        if spec.id.is_empty() {
            return Err(mlua::Error::runtime("provider model id must not be empty"));
        }
        let mt = lua.create_table()?;
        mt.set("id", spec.id.as_str())?;
        mt.set("name", spec.name.as_deref().unwrap_or(spec.id.as_str()))?;
        mt.set("context_window", spec.context_window.unwrap_or(128_000))?;
        mt.set("max_output", spec.max_output.unwrap_or(16_384))?;
        if let Some(reasoning) = spec.reasoning {
            mt.set("reasoning", reasoning)?;
        }
        if let Some(efforts) = &spec.efforts {
            let arr = lua.create_table()?;
            for e in efforts {
                arr.raw_push(e.as_str())?;
            }
            mt.set("efforts", arr)?;
        }
        if let Some(vision) = spec.vision {
            mt.set("vision", vision)?;
        }
        if let Some(cost) = &spec.cost {
            let ct = lua.create_table()?;
            if let Some(v) = cost.input {
                ct.set("input", v)?;
            }
            if let Some(v) = cost.output {
                ct.set("output", v)?;
            }
            if let Some(v) = cost.cache_read {
                ct.set("cache_read", v)?;
            }
            if let Some(v) = cost.cache_write {
                ct.set("cache_write", v)?;
            }
            mt.set("cost", ct)?;
        }
        models_table.raw_push(mt)?;
    }
    provider_table.set("models", models_table)?;

    let weak = Rc::downgrade(conn);
    let weak_host = Arc::downgrade(host);
    let session_id_for_stream = session_id.to_owned();
    let reg_id = id.to_owned();
    let prov_name = def.name.clone();
    let reg_cancel = cancel.clone();
    let stream_fn = lua.create_async_function(move |lua, (req, sink): (Table, Option<Function>)| {
        let weak = weak.clone();
        let weak_host = weak_host.clone();
        let session_id_for_stream = session_id_for_stream.clone();
        let reg_id = reg_id.clone();
        let prov_name = prov_name.clone();
        let reg_cancel = reg_cancel.clone();
        async move {
            let Some(conn) = weak.upgrade() else {
                return Err(mlua::Error::runtime("RPC host disconnected"));
            };
            if reg_cancel.is_cancelled() || !conn.caps.borrow().callbacks || conn.closed.get() {
                return Err(mlua::Error::runtime("provider registration is no longer active"));
            }
            let cap_rev = conn.cap_revision.get();
            let req_cancel = req
                .get::<Option<AnyUserData>>("cancel")
                .ok()
                .flatten()
                .and_then(|ud| ud.borrow::<Token>().ok().map(|t| t.clone()));
            if req_cancel.as_ref().is_some_and(|t| t.0.is_cancelled()) {
                return Err(mlua::Error::runtime("aborted"));
            }
            let (request_json, model_id) = request_to_json(&lua, &req)?;

            let sn = conn.next_id.get();
            conn.next_id.set(sn + 1);
            let stream_id = format!("stream-{}-{sn}", conn.ctx_id);

            let (update_tx, guard) = match sink {
                Some(sink_fn) => {
                    let (tx, rx) = mpsc::channel::<J>(1024);
                    let worker = spawn_delta_worker(
                        Rc::downgrade(&conn),
                        lua.clone(),
                        sink_fn,
                        req_cancel.clone(),
                        reg_cancel.clone(),
                        rx,
                    );
                    (Some(tx.clone()), Some(DeltaWorkerGuard { tx: Some(tx), worker: Some(worker) }))
                }
                None => (None, None),
            };

            let session_id = Some(session_id_for_stream);
            let turn_id = match weak_host.upgrade() {
                Some(h) => h.state().await.get("turn_id").and_then(J::as_str).map(str::to_string),
                None => None,
            };
            let params = serde_json::to_value(proto::CallbackCallParams {
                registration_id: reg_id,
                callback: "stream".into(),
                session_id,
                turn_id,
                call_id: None,
                caller_id: None,
                arguments: json!({
                    "provider": prov_name.clone(),
                    "stream_id": stream_id,
                    "request": request_json,
                }),
            })
            .map_err(mlua::Error::external)?;

            let result = match &req_cancel {
                Some(tok) => tokio::select! {
                    biased;
                    _ = reg_cancel.cancelled() => return Err(mlua::Error::runtime("provider unregistered")),
                    _ = tok.0.cancelled() => return Err(mlua::Error::runtime("aborted")),
                    res = conn.call_result_with_updates(methods::CALLBACK_CALL, params, Some(conn.timeout.get()), update_tx) => res,
                },
                None => tokio::select! {
                    biased;
                    _ = reg_cancel.cancelled() => return Err(mlua::Error::runtime("provider unregistered")),
                    res = conn.call_result_with_updates(methods::CALLBACK_CALL, params, Some(conn.timeout.get()), update_tx) => res,
                },
            };

            let value = result.map_err(mlua::Error::external)?;
            if reg_cancel.is_cancelled()
                || conn.closed.get()
                || conn.cap_revision.get() != cap_rev
                || !conn.caps.borrow().callbacks
            {
                return Err(mlua::Error::runtime("provider registration is no longer active"));
            }
            if let Some(g) = guard {
                g.finish().await;
            }
            let normalized = normalize_assistant_message(value, &prov_name, model_id.as_deref())?;
            mare_shared::lua::json_to_lua_lossless(&lua, &normalized)
        }
    })?;
    provider_table.set("stream", stream_fn)?;

    let release: Value = mare_shared::authority::act_for(
        None,
        super::tree_hooks::connection_call_on(host, ctx_id, "llm", "register_provider", provider_table),
    )
    .await?;
    let remove = super::tree_hooks::release_fn(lua, release)?;
    host.kernel
        .insert_connection_registration(ctx_id, Some(id.to_owned()), Value::Function(remove), Some(cancel))
        .map_err(mlua::Error::external)?;
    Ok(())
}

async fn register(
    conn: &Rc<Conn>,
    scope: &ResolvedRegistrationScope,
    def: proto::ProviderRegisterParams,
) -> mlua::Result<J> {
    if !conn.caps.borrow().callbacks {
        return Err(mlua::Error::runtime("callbacks capability is required"));
    }
    if !valid_provider_name(&def.name) || def.models.is_empty() || def.models.len() > 128 {
        return Err(mlua::Error::runtime("invalid provider name or model list"));
    }
    let targets = resolve_registration_targets(conn, scope).map_err(|e| mlua::Error::runtime(e.message()))?;
    let mut target_ctxs = Vec::with_capacity(targets.len());
    for rt in &targets {
        let ctx_id =
            conn.ensure_session_ctx(&rt.session_id, &rt.host).await.map_err(|e| mlua::Error::runtime(e.message()))?;
        if rt.host.kernel.owner_registrations_matching(ctx_id, "provider:").len() >= 64 {
            return Err(mlua::Error::runtime("provider registration limit exceeded"));
        }
        target_ctxs.push((rt.session_id.clone(), rt.host.clone(), ctx_id));
    }
    let n = conn.next_id.get();
    conn.next_id.set(n + 1);
    let id = format!("provider:{}-{n}", conn.ctx_id);
    for (idx, (sid, host, ctx_id)) in target_ctxs.iter().enumerate() {
        let cancel = CancellationToken::new();
        if let Err(err) = install_provider_on(conn, sid, host, *ctx_id, &id, cancel, &def).await {
            for (_, prev_host, prev_ctx) in &target_ctxs[..idx] {
                let _ = prev_host.kernel.release_registration(*prev_ctx, &id).await;
            }
            return Err(err);
        }
    }
    if matches!(scope, ResolvedRegistrationScope::All) {
        conn.global_registrations.borrow_mut().providers.push((id.clone(), def.clone()));
    }
    Ok(json!({ "id": id, "name": def.name }))
}

pub(super) async fn inject_globals_for_session(conn: &Rc<Conn>, rt: &Rc<SessionRuntime>) {
    let entries = conn.global_registrations.borrow().providers.clone();
    if entries.is_empty() {
        return;
    }
    let Ok(ctx_id) = conn.ensure_session_ctx(&rt.session_id, &rt.host).await else {
        return;
    };
    for (id, def) in entries {
        if let Err(e) =
            install_provider_on(conn, &rt.session_id, &rt.host, ctx_id, &id, CancellationToken::new(), &def).await
        {
            tracing::warn!("rpc global provider inject into {}: {e}", rt.session_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Like Codex app-server's legacy-field validation test, exercise the old wire spelling at
    // the boundary: codex-rs/app-server/tests/suite/v2/request_validation.rs:30.
    #[test]
    fn provider_response_does_not_accept_legacy_stop_reason() {
        let result = normalize_assistant_message(json!({"stopReason": "stop"}), "test", None);
        assert!(result.is_err(), "legacy stopReason must be rejected: {result:?}");
    }

    #[test]
    fn provider_response_does_not_accept_legacy_error_kind() {
        let result = normalize_assistant_message(json!({"errorKind": "transport"}), "test", None);
        assert!(result.is_err(), "legacy errorKind must be rejected: {result:?}");
    }

    #[test]
    fn provider_response_preserves_snake_case_and_opaque_metadata() {
        let input = json!({"stop_reason": "error", "error_kind": "transport", "metadata": {"vendorKey": "value"}});
        let result = normalize_assistant_message(input, "test", Some("model")).unwrap();
        assert_eq!(result["stop_reason"], "error");
        assert_eq!(result["error_kind"], "transport");
        assert_eq!(result["metadata"]["vendorKey"], "value");
        assert_eq!(result["role"], "assistant");
        assert_eq!(result["provider"], "test");
        assert_eq!(result["model"], "model");
    }
}
