//! Custom records use the same public session service and durability barrier as Lua.
use super::*;

fn is_reserved_record_kind(kind: &str) -> bool {
    kind == "job"
        || ["permission/", "sandbox/", "approval/", "agent/", "session/", "working-directory/"]
            .iter()
            .any(|prefix| kind.starts_with(prefix))
}

pub(super) async fn write(host: &Host, params: proto::SessionRecordParams) -> Result<J> {
    if is_reserved_record_kind(&params.kind) {
        anyhow::bail!("session.record cannot write reserved internal kind: {}", params.kind);
    }
    let lua = host.lua();
    let args = vec![
        json!(params.kind),
        json!(params.data),
        json!({
            "sync": params.sync,
            "persist": params.persist,
            "session_id": params.session_id,
            "generation": params.generation,
        }),
    ];
    let mut values = MultiValue::new();
    for arg in args {
        values.push_back(json_to_lua(lua, &arg)?);
    }
    let mut result = host.call_service("session", "record", values).await?;
    if !matches!(result.pop_front(), Some(Value::Boolean(true))) {
        let error = result.pop_front().map(|v| lua_to_json(lua, v)).transpose()?.unwrap_or(J::Null);
        anyhow::bail!("session record was not acknowledged: {}", error.as_str().unwrap_or("unknown error"));
    }
    Ok(json!({
        "written": true,
        "durable": params.sync,
        "sessionId": params.session_id,
        "generation": params.generation,
    }))
}

pub(super) async fn read(host: &Host, params: proto::SessionRecordsParams) -> Result<J> {
    let lua = host.lua();
    let args = MultiValue::from_vec(vec![
        json_to_lua(lua, &json!(params.kind))?,
        json_to_lua(lua, &json!({ "session_id": params.session_id, "generation": params.generation }))?,
    ]);
    let mut result = host.call_service("session", "records", args).await?;
    match result.pop_front() {
        Some(Value::Nil) | None => {
            let error = result.pop_front().map(|v| lua_to_json(lua, v)).transpose()?.unwrap_or(J::Null);
            anyhow::bail!("stale session record read: {}", error.as_str().unwrap_or("unknown error"));
        }
        Some(value) => lua_to_json(lua, value).map_err(Into::into),
    }
}
