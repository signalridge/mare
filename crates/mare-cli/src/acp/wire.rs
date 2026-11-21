//! ACP outbound serialization: project once before sending a response or client request.

use agent_client_protocol::Client;
use agent_client_protocol::v1::schema::{RequestPermissionRequest, RequestPermissionResponse, SessionNotification};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{JsonRpcResponse, Result, UntypedMessage};
use mare_shared::wire_projection::WireProjector;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::AcpErr;

fn project<T: Serialize + DeserializeOwned>(value: T, projectors: &[WireProjector]) -> Result<T> {
    if !projectors.iter().any(WireProjector::is_active) {
        return Ok(value);
    }
    let json = serde_json::to_value(value).map_err(|_| agent_client_protocol::Error::internal_error())?;
    serde_json::from_value(project_value(json, projectors)).map_err(|_| agent_client_protocol::Error::internal_error())
}

fn project_value(mut json: Value, projectors: &[WireProjector]) -> Value {
    for projector in projectors {
        projector.project_json(&mut json);
    }
    json
}

pub(super) fn project_error(
    mut error: agent_client_protocol::Error,
    projector: &WireProjector,
) -> agent_client_protocol::Error {
    error.message = projector.project_str(&error.message);
    if let Some(data) = &mut error.data {
        projector.project_json(data);
    }
    error
}

pub(super) fn send_reply<T>(
    responder: Responder<T>,
    value: std::result::Result<T, AcpErr>,
    projectors: &[WireProjector],
) -> Result<()>
where
    T: Serialize + DeserializeOwned + JsonRpcResponse,
{
    match value {
        Ok(value) => match project(value, projectors) {
            Ok(value) => responder.respond(value),
            Err(error) => responder.respond_with_error(error),
        },
        Err(error) => responder.respond_with_error(error.into_rpc()),
    }
}

pub(super) fn send_update(conn: &ConnectionTo<Client>, session: &str, update: Value, projectors: &[WireProjector]) {
    let notification = json!({ "sessionId": session, "update": update });
    if serde_json::from_value::<SessionNotification>(notification.clone()).is_err() {
        return;
    }
    if let Ok(notification) = UntypedMessage::new("session/update", project_value(notification, projectors)) {
        let _ = conn.send_notification(notification);
    }
}

pub(super) async fn request_permission(
    conn: &ConnectionTo<Client>,
    request: RequestPermissionRequest,
    projectors: &[WireProjector],
) -> Result<RequestPermissionResponse> {
    let request = serde_json::to_value(request).map_err(|_| agent_client_protocol::Error::internal_error())?;
    let request = UntypedMessage::new("session/request_permission", project_value(request, projectors))?;
    let response = conn.send_request(request).block_task().await?;
    serde_json::from_value(response).map_err(|_| agent_client_protocol::Error::internal_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{
        PermissionOption, PermissionOptionKind, ToolCallUpdate, ToolCallUpdateFields,
    };

    #[test]
    fn outgoing_responses_errors_requests_and_notifications_hide_registered_values() {
        let lua = mlua::Lua::new();
        let mare = lua.create_table().unwrap();
        lua.globals().set("mare", mare.clone()).unwrap();
        mare_binding::projection::install(&lua, &mare).unwrap();
        let secret = "ACP_WIRE_SECRET_42\nquoted\"value";
        lua.globals().set("SECRET", secret).unwrap();
        let _lease: mlua::Value = lua.load("return mare.projection.register(SECRET)").eval().unwrap();
        let projector = mare_shared::wire_projection::hook(&lua).unwrap();

        let response = project(json!({ "result": { "nested": [secret] } }), std::slice::from_ref(&projector)).unwrap();
        assert!(!response.to_string().contains("ACP_WIRE_SECRET_42"), "{response}");
        assert!(response["result"]["nested"][0].as_str().unwrap().contains("[[mare-value:"));

        let mut error = agent_client_protocol::Error::invalid_params().data(json!({ "reason": secret }));
        error.message = format!("failure: {secret}");
        let error = project_error(error, &projector);
        assert!(!serde_json::to_string(&error).unwrap().contains("ACP_WIRE_SECRET_42"));
        assert!(error.message.contains("[[mare-value:"));
        assert!(error.data.unwrap()["reason"].as_str().unwrap().contains("[[mare-value:"));

        let notification: SessionNotification = serde_json::from_value(json!({
            "sessionId": "s", "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": secret } }
        }))
        .unwrap();
        let notification = project(notification, std::slice::from_ref(&projector)).unwrap();
        assert!(!serde_json::to_string(&notification).unwrap().contains("ACP_WIRE_SECRET_42"));

        let call =
            ToolCallUpdate::new("call", ToolCallUpdateFields::new().title(secret).raw_input(json!({ "text": secret })));
        let request = RequestPermissionRequest::new(
            "s",
            call,
            vec![PermissionOption::new("allow-once", "Allow", PermissionOptionKind::AllowOnce)],
        );
        let request = project(request, std::slice::from_ref(&projector)).unwrap();
        assert!(!serde_json::to_string(&request).unwrap().contains("ACP_WIRE_SECRET_42"));
    }
}
