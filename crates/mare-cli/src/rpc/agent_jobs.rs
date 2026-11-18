//! RPC handlers for `agent.*` (subagent control).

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
        other => Err(rpc_err(codes::METHOD_NOT_FOUND, format!("unknown method `{other}`"))),
    }
}
