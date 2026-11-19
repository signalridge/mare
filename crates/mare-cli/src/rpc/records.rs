//! Custom records use the same public session service and durability barrier as Lua.
use super::*;

fn is_reserved_record_kind(kind: &str) -> bool {
    kind == "job"
        || ["permission/", "sandbox/", "approval/", "agent/", "session/", "working-directory/"]
            .iter()
            .any(|prefix| kind.starts_with(prefix))
}

pub(super) async fn write(conn: &Conn, params: proto::SessionRecordParams) -> Result<J, proto::RpcError> {
    if is_reserved_record_kind(&params.kind) {
        return Err(proto::RpcError::core(
            proto::ErrorCode::InvalidArguments,
            format!("session.record cannot write reserved internal kind: {}", params.kind),
        ));
    }
    let identity = require_session_target(conn, &params.session_id, params.expected_epoch.as_deref()).await?;
    let lua = conn.host.lua();
    let args = vec![
        json!(params.kind),
        json!(params.data),
        json!({
            "sync": params.sync,
            "persist": params.persist,
            "session_id": params.session_id,
            "generation": identity.generation,
        }),
    ];
    let mut values = MultiValue::new();
    for arg in args {
        values.push_back(json_to_lua(lua, &arg).map_err(|e| failure(e.into()))?);
    }
    let mut result = conn.host.call_service("session", "record", values).await.map_err(failure)?;
    if !matches!(result.pop_front(), Some(Value::Boolean(true))) {
        let error = result
            .pop_front()
            .map(|v| lua_to_json(lua, v))
            .transpose()
            .map_err(|e| failure(e.into()))?
            .unwrap_or(J::Null);
        return Err(proto::RpcError::coded(
            "stale_session",
            format!("session record was not acknowledged: {}", error.as_str().unwrap_or("unknown error")),
        ));
    }
    Ok(serde_json::to_value(proto::SessionRecordResult {
        written: true,
        durable: params.sync,
        session_id: params.session_id,
        session_epoch: Some(identity.session_epoch),
    })
    .unwrap_or(J::Null))
}

pub(super) async fn read(conn: &Conn, params: proto::SessionRecordsParams) -> Result<J, proto::RpcError> {
    let identity = require_session_target(conn, &params.session_id, params.expected_epoch.as_deref()).await?;
    let lua = conn.host.lua();
    let args = MultiValue::from_vec(vec![
        json_to_lua(lua, &json!(params.kind)).map_err(|e| failure(e.into()))?,
        json_to_lua(lua, &json!({ "session_id": params.session_id, "generation": identity.generation }))
            .map_err(|e| failure(e.into()))?,
    ]);
    let mut result = conn.host.call_service("session", "records", args).await.map_err(failure)?;
    match result.pop_front() {
        Some(Value::Nil) | None => {
            let error = result
                .pop_front()
                .map(|v| lua_to_json(lua, v))
                .transpose()
                .map_err(|e| failure(e.into()))?
                .unwrap_or(J::Null);
            Err(proto::RpcError::coded(
                "stale_session",
                format!("stale session record read: {}", error.as_str().unwrap_or("unknown error")),
            ))
        }
        Some(value) => lua_to_json(lua, value).map_err(|e| failure(e.into())),
    }
}
