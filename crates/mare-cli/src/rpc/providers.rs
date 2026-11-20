//! Host-owned streaming LLM provider registration (`providers.register` / `providers.unregister`).

use std::rc::Weak;

use mare_binding::task::Token;
use tokio_util::sync::CancellationToken;

use super::*;

pub(super) struct Registration {
    remove: Function,
    cancel: CancellationToken,
}

pub(super) struct ActiveStream {
    id: u64,
    tx: mpsc::Sender<J>,
    cancel: Option<Token>,
}

struct ActiveStreamGuard<'a> {
    conn: &'a Conn,
    stream_id: String,
    id: u64,
    tx: Option<mpsc::Sender<J>>,
    worker: Option<tokio::task::JoinHandle<()>>,
}

impl ActiveStreamGuard<'_> {
    fn deactivate(&self) {
        let mut map = self.conn.active_provider_streams.borrow_mut();
        if map.get(&self.stream_id).is_some_and(|e| e.id == self.id) {
            map.remove(&self.stream_id);
        }
    }

    async fn finish(mut self) {
        self.deactivate();
        drop(self.tx.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
    }
}

impl Drop for ActiveStreamGuard<'_> {
    fn drop(&mut self) {
        self.deactivate();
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

pub(super) async fn withdraw_all(conn: &Rc<Conn>) {
    let entries = std::mem::take(&mut *conn.provider_registrations.borrow_mut());
    for registration in entries.values() {
        registration.cancel.cancel();
    }
    for (_, registration) in entries {
        if let Err(error) = mare_kernel::release_disposer(conn.host.lua(), registration.remove).await {
            tracing::warn!("RPC provider cleanup: {error}");
        }
    }
}

pub(super) fn handle_stream_delta(conn: &Conn, params: proto::ProviderStreamDeltaParams) {
    if conn.closed.get() || conn.shutdown.get() || conn.output_lost.get() || !conn.caps.borrow().providers {
        return;
    }
    let tx = {
        let mut map = conn.active_provider_streams.borrow_mut();
        let Some(entry) = map.get(&params.stream_id) else {
            return;
        };
        if entry.cancel.as_ref().is_some_and(|t| t.0.is_cancelled()) {
            map.remove(&params.stream_id);
            return;
        }
        entry.tx.clone()
    };
    if let Err(err) = tx.try_send(params.event) {
        tracing::debug!("rpc: dropping provider.stream_delta for {}: {err}", params.stream_id);
    }
}

pub(super) async fn handle(conn: &Rc<Conn>, method: &str, params: &Option<J>) -> Result<J, (&'static str, String)> {
    let invalid = |message: String| ("invalid_arguments", message);
    match method {
        methods::PROVIDERS_REGISTER => {
            let def: proto::ProviderRegisterParams = params_req(params).map_err(invalid)?;
            validate_registration_scope(conn, def.scope, def.session_id.as_deref()).await.map_err(error_pair)?;
            register(conn, def).await.map_err(|e| ("invalid_arguments", e.to_string()))
        }
        methods::PROVIDERS_UNREGISTER => {
            let req: proto::ProviderUnregisterParams = params_req(params).map_err(invalid)?;
            let registration = conn.provider_registrations.borrow_mut().remove(&req.id);
            let removed = if let Some(registration) = registration {
                registration.cancel.cancel();
                mare_kernel::release_disposer(conn.host.lua(), registration.remove)
                    .await
                    .map_err(|e| ("internal", e.to_string()))?;
                true
            } else {
                false
            };
            Ok(json!({ "removed": removed }))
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
                || !conn.caps.borrow().providers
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

fn normalize_assistant_message(mut value: J, provider_name: &str, model_id: Option<&str>) -> J {
    if let Some(obj) = value.as_object_mut() {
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
        if !obj.contains_key("stop_reason")
            && let Some(sr) = obj.remove("stopReason")
        {
            obj.insert("stop_reason".into(), sr);
        }
        if !obj.contains_key("error_kind")
            && let Some(ek) = obj.remove("errorKind")
        {
            obj.insert("error_kind".into(), ek);
        }
    }
    value
}

async fn register(conn: &Rc<Conn>, def: proto::ProviderRegisterParams) -> mlua::Result<J> {
    if !conn.caps.borrow().providers {
        return Err(mlua::Error::runtime("providers callback capability is required"));
    }
    if !valid_provider_name(&def.name) || def.models.is_empty() || def.models.len() > 128 {
        return Err(mlua::Error::runtime("invalid provider name or model list"));
    }
    if !conn.granted(&format!("provider-register:{}", def.name)) {
        return Err(mlua::Error::runtime("provider registration is not allowed on this connection"));
    }
    if conn.provider_registrations.borrow().len() >= 64 {
        return Err(mlua::Error::runtime("provider registration limit exceeded"));
    }
    if !def.replace {
        let existing: Value = mare_shared::authority::act_for(
            None,
            super::tree_hooks::connection_call(conn, "llm", "provider", def.name.clone()),
        )
        .await?;
        if !existing.is_nil() {
            return Err(mlua::Error::runtime("provider already registered; replacement must be explicit"));
        }
    }

    let lua = conn.host.lua();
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

    let n = conn.next_id.get();
    conn.next_id.set(n + 1);
    let id = format!("provider-{}-{n}", conn.ctx_id);
    let cancel = CancellationToken::new();

    let weak = Rc::downgrade(conn);
    let reg_id = id.clone();
    let prov_name = def.name.clone();
    let reg_cancel = cancel.clone();
    let stream_fn = lua.create_async_function(move |lua, (req, sink): (Table, Option<Function>)| {
        let weak = weak.clone();
        let reg_id = reg_id.clone();
        let prov_name = prov_name.clone();
        let reg_cancel = reg_cancel.clone();
        async move {
            let Some(conn) = weak.upgrade() else {
                return Err(mlua::Error::runtime("RPC host disconnected"));
            };
            if reg_cancel.is_cancelled() || !conn.caps.borrow().providers || conn.closed.get() {
                return Err(mlua::Error::runtime("provider registration is no longer active"));
            }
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

            let guard = sink.map(|sink_fn| {
                let (tx, rx) = mpsc::channel::<J>(1024);
                let worker = spawn_delta_worker(
                    Rc::downgrade(&conn),
                    lua.clone(),
                    sink_fn,
                    req_cancel.clone(),
                    reg_cancel.clone(),
                    rx,
                );
                conn.active_provider_streams
                    .borrow_mut()
                    .insert(stream_id.clone(), ActiveStream { id: sn, tx: tx.clone(), cancel: req_cancel.clone() });
                ActiveStreamGuard {
                    conn: &conn,
                    stream_id: stream_id.clone(),
                    id: sn,
                    tx: Some(tx),
                    worker: Some(worker),
                }
            });

            let params = serde_json::to_value(proto::ProviderStreamParams {
                registration_id: reg_id,
                provider: prov_name.clone(),
                stream_id,
                request: request_json,
            })
            .map_err(mlua::Error::external)?;

            let result = match &req_cancel {
                Some(tok) => tokio::select! {
                    biased;
                    _ = reg_cancel.cancelled() => return Err(mlua::Error::runtime("provider unregistered")),
                    _ = tok.0.cancelled() => return Err(mlua::Error::runtime("aborted")),
                    res = conn.call_result(methods::PROVIDER_STREAM, params, Some(conn.timeout.get())) => res,
                },
                None => tokio::select! {
                    biased;
                    _ = reg_cancel.cancelled() => return Err(mlua::Error::runtime("provider unregistered")),
                    res = conn.call_result(methods::PROVIDER_STREAM, params, Some(conn.timeout.get())) => res,
                },
            };

            let value = result.map_err(mlua::Error::external)?;
            if let Some(g) = guard {
                g.finish().await;
            }
            let normalized = normalize_assistant_message(value, &prov_name, model_id.as_deref());
            mare_shared::lua::json_to_lua_lossless(&lua, &normalized)
        }
    })?;
    provider_table.set("stream", stream_fn)?;

    // The protocol authorized this provider above. Call the internal method with host authority,
    // but through the connection's ctx so the registration is an effect of that connection.
    let release: Value = mare_shared::authority::act_for(
        None,
        super::tree_hooks::connection_call(conn, "llm", "register_provider", provider_table),
    )
    .await?;
    let remove = super::tree_hooks::release_fn(lua, release)?;
    conn.provider_registrations.borrow_mut().insert(id.clone(), Registration { remove, cancel });
    Ok(json!({ "id": id, "name": def.name }))
}
