//! RPC handlers for `agent.*` (subagent control) and `jobs.*` (background job control).

use super::*;

fn rpc_err(code: i64, message: impl Into<String>) -> proto::RpcError {
    proto::RpcError { code, message: message.into(), data: None }
}

fn invalid(message: impl Into<String>) -> proto::RpcError {
    rpc_err(codes::INVALID_PARAMS, message)
}

fn internal(err: anyhow::Error) -> proto::RpcError {
    super::failure(err)
}

fn jobs_service(host: &Host) -> Result<Table, proto::RpcError> {
    host.service_table("jobs").ok_or_else(|| rpc_err(codes::INTERNAL_ERROR, "jobs service unavailable"))
}

fn sanitize_job_table(lua: &mlua::Lua, t: &Table) -> Result<J, proto::RpcError> {
    let mut map = serde_json::Map::new();
    for pair in t.pairs::<Value, Value>() {
        let (k, v) = pair.map_err(|e| internal(e.into()))?;
        let Some(key) = k.as_string() else { continue };
        let key = key.to_str().map_err(|e| internal(e.into()))?.to_string();
        if key == "handle" {
            continue;
        }
        if let Ok(json_v) = lua_to_json(lua, v) {
            map.insert(key, json_v);
        }
    }
    Ok(J::Object(map))
}

pub(super) async fn handle(conn: &Rc<Conn>, method: &str, p: &Option<J>) -> Result<J, proto::RpcError> {
    let host = &conn.host;
    match method {
        methods::AGENT_SPAWN => {
            let sp: proto::AgentSpawnParams = params_req(p).map_err(invalid)?;
            let mut spec = serde_json::to_value(&sp).map_err(|e| internal(e.into()))?;
            if let (Some(run_id), Some(obj)) = (sp.run_id, spec.as_object_mut()) {
                obj.insert("run_id".into(), J::String(run_id));
            }
            if !conn.primary
                && let Some(obj) = spec.as_object_mut()
            {
                obj.insert("source".into(), J::String("peer".into()));
            }
            let info = host.agent_spawn(spec).map_err(|e| invalid(e.to_string()))?;
            Ok(serde_json::to_value(info).unwrap_or(J::Null))
        }
        methods::AGENT_LIST => {
            let agents = host.agent_list();
            Ok(json!({ "agents": agents }))
        }
        methods::AGENT_GET => {
            let gp: proto::AgentGetParams = params_req(p).map_err(invalid)?;
            let info = host.agent_get(&gp.id).ok_or_else(|| invalid(format!("unknown agent: {}", gp.id)))?;
            Ok(serde_json::to_value(info).unwrap_or(J::Null))
        }
        methods::AGENT_WAIT => {
            let wp: proto::AgentWaitParams = params_req(p).map_err(invalid)?;
            let res = host.agent_wait(&wp.id, wp.timeout_ms, Some(request_cancel())).await.map_err(invalid)?;
            Ok(serde_json::to_value(res).unwrap_or(J::Null))
        }
        methods::AGENT_STEER => {
            let sp: proto::AgentSteerParams = params_req(p).map_err(invalid)?;
            let source = (!conn.primary).then(|| "peer".to_string());
            let delivered = host.agent_steer_with(&sp.id, sp.text, source).map_err(invalid)?;
            Ok(json!({ "delivered": delivered }))
        }
        methods::AGENT_CANCEL => {
            let cp: proto::AgentCancelParams = params_req(p).map_err(invalid)?;
            let cancelled = host.agent_cancel(&cp.id).map_err(invalid)?;
            Ok(json!({ "cancelled": cancelled }))
        }
        methods::JOBS_LIST => {
            let lp: proto::JobsListParams = params(p).map_err(invalid)?;
            let lua = host.lua();
            let svc = jobs_service(host)?;
            let f: Function = svc.get("list").map_err(|e| internal(e.into()))?;
            let owner_val = match lp.owner {
                Some(o) => Value::String(lua.create_string(&o).map_err(|e| internal(e.into()))?),
                None => Value::Nil,
            };
            let list: Table =
                f.call_async((svc.clone(), Value::Nil, owner_val)).await.map_err(|e| internal(e.into()))?;
            let mut jobs = Vec::new();
            for pair in list.sequence_values::<Table>() {
                let job_t = pair.map_err(|e| internal(e.into()))?;
                jobs.push(sanitize_job_table(lua, &job_t)?);
            }
            Ok(json!({ "jobs": jobs }))
        }
        methods::JOBS_READ => {
            let rp: proto::JobsReadParams = params_req(p).map_err(invalid)?;
            let lua = host.lua();
            let svc = jobs_service(host)?;
            let f: Function = svc.get("read").map_err(|e| internal(e.into()))?;
            let opts = if let Some(max) = rp.max_bytes {
                let t = lua.create_table().map_err(|e| internal(e.into()))?;
                t.set("max_bytes", max).map_err(|e| internal(e.into()))?;
                Value::Table(t)
            } else {
                Value::Nil
            };
            let res: MultiValue =
                f.call_async((svc.clone(), Value::Nil, rp.id.clone(), opts)).await.map_err(|e| internal(e.into()))?;
            let mut it = res.into_iter();
            let Some(Value::String(text)) = it.next() else {
                return Err(invalid(format!("unknown job: {}", rp.id)));
            };
            let meta = it.next().and_then(|v| lua_to_json(lua, v).ok());
            let dropped = meta.as_ref().and_then(|m| m.get("dropped").and_then(J::as_u64));
            let done = meta.as_ref().and_then(|m| m.get("done").and_then(J::as_bool));
            Ok(json!({
                "text": text.to_str().map_err(|e| internal(e.into()))?.to_string(),
                "dropped": dropped,
                "done": done,
            }))
        }
        methods::JOBS_BACKGROUND => {
            let bp: proto::JobsBackgroundParams = params_req(p).map_err(invalid)?;
            let svc = jobs_service(host)?;
            let get_fn: Function = svc.get("get").map_err(|e| internal(e.into()))?;
            let found: Value =
                get_fn.call_async((svc.clone(), Value::Nil, bp.id.clone())).await.map_err(|e| internal(e.into()))?;
            if found.is_nil() {
                return Err(invalid(format!("unknown job: {}", bp.id)));
            }
            let bg_fn: Function = svc.get("background").map_err(|e| internal(e.into()))?;
            bg_fn.call_async::<Value>((svc.clone(), Value::Nil, bp.id)).await.map_err(|e| internal(e.into()))?;
            Ok(ok())
        }
        methods::JOBS_KILL => {
            let kp: proto::JobsKillParams = params_req(p).map_err(invalid)?;
            let lua = host.lua();
            let svc = jobs_service(host)?;
            let f: Function = svc.get("kill").map_err(|e| internal(e.into()))?;
            let opts = if let Some(silent) = kp.silent {
                let t = lua.create_table().map_err(|e| internal(e.into()))?;
                t.set("silent", silent).map_err(|e| internal(e.into()))?;
                Value::Table(t)
            } else {
                Value::Nil
            };
            let killed: bool = f
                .call_async((svc.clone(), Value::Nil, kp.id, kp.reason, opts))
                .await
                .map_err(|e| internal(e.into()))?;
            Ok(json!({ "killed": killed }))
        }
        other => Err(rpc_err(codes::METHOD_NOT_FOUND, format!("unknown method `{other}`"))),
    }
}
