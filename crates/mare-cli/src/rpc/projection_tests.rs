use super::*;

#[test]
fn rpc_responses_errors_callbacks_and_notifications_hide_registered_values() {
    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    lua.globals().set("mare", mare.clone()).unwrap();
    mare_binding::projection::install(&lua, &mare).unwrap();
    let secret = "RPC_WIRE_SECRET_42\nquoted\"value";
    lua.globals().set("SECRET", secret).unwrap();
    let _lease: mlua::Value = lua.load("return mare.projection.register(SECRET)").eval().unwrap();
    let projector = mare_shared::wire_projection::hook(&lua).unwrap();
    let messages = [
        Message::response(RequestId::Number(1), json!({ "nested": [secret] })),
        Message::rpc_error(
            Some(RequestId::Number(2)),
            proto::RpcError::core(proto::ErrorCode::InvalidArguments, format!("bad {secret}"))
                .with_data(json!({ "reason": secret })),
        ),
        Message::request(RequestId::Number(3), methods::CALLBACK_CALL, json!({ "arguments": { "text": secret } })),
        Message::notification("probe/notification", json!({ "text": secret })),
        Message::notification(methods::EVENT, json!({ "data": { "text": secret } })),
    ];
    for message in messages {
        let wire = serde_json::to_string(&project_message(&message, &projector)).unwrap();
        assert!(!wire.contains("RPC_WIRE_SECRET_42"), "registered value leaked: {wire}");
        assert!(wire.contains("[[mare-value:"), "projected value missing: {wire}");
    }
}
