//! Generic query bridge; no provider/domain-specific host path.
use super::*;

pub(super) async fn call(host: &Host, params: proto::QueryCallParams) -> Result<J> {
    let lua = host.lua();
    let arguments = MultiValue::from_vec(vec![
        Value::String(lua.create_string(&params.operation)?),
        json_to_lua(lua, &params.arguments)?,
        json_to_lua(lua, &json!({ "provider": params.provider }))?,
    ]);
    let result =
        host.call_service_ephemeral("query", "call", arguments).await.map_err(|error| super::coded(lua, error))?;
    Ok(match result.into_iter().next() {
        Some(v) => lua_to_json(lua, v)?,
        None => J::Null,
    })
}
